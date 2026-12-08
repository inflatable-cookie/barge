mod upstreams;

use std::convert::Infallible;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{atomic::Ordering::Relaxed, Arc};
use std::time::Duration;

use http_body_util::{combinators::UnsyncBoxBody, BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{self, HeaderName, HeaderValue};
use hyper::http::uri::{Authority, Scheme};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{HeaderMap, Method, Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::io::{copy_bidirectional, AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use crate::host::Scope;
use crate::registration::Shared;
use crate::routes::normalize_name;

pub(crate) use upstreams::Upstreams;

type Body = UnsyncBoxBody<Bytes, hyper::Error>;
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(300);

enum ResponseHeadError<E> {
    Upstream(E),
    Timeout,
}

async fn response_head<F, T, E>(future: F, limit: Duration) -> Result<T, ResponseHeadError<E>>
where
    F: Future<Output = Result<T, E>>,
{
    match timeout(limit, future).await {
        Ok(Ok(response)) => Ok(response),
        Ok(Err(error)) => Err(ResponseHeadError::Upstream(error)),
        Err(_) => Err(ResponseHeadError::Timeout),
    }
}

pub(crate) async fn serve(
    stream: TcpStream,
    peer: SocketAddr,
    shared: Arc<Shared>,
    scope: Scope,
    tls: Option<TlsAcceptor>,
) {
    if let Some(acceptor) = tls {
        match timeout(HEADER_TIMEOUT, acceptor.accept(stream)).await {
            Ok(Ok(stream)) => {
                let sni = stream
                    .get_ref()
                    .1
                    .server_name()
                    .and_then(|name| normalize_name(name).ok());
                serve_http(stream, peer, shared, scope, sni.as_deref()).await;
            }
            Ok(Err(error)) => tracing::debug!(%error, "gateway TLS handshake failed"),
            Err(_) => tracing::debug!("gateway TLS handshake timed out"),
        }
    } else {
        serve_http(stream, peer, shared, scope, None).await;
    }
}

async fn serve_http(
    stream: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    peer: SocketAddr,
    state: Arc<Shared>,
    scope: Scope,
    sni: Option<&str>,
) {
    let service = service_fn(|request| async {
        Ok::<_, Infallible>(handle(request, peer, &state, &scope, sni).await)
    });
    if let Err(error) = http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT)
        .serve_connection(TokioIo::new(stream), service)
        .with_upgrades()
        .await
    {
        tracing::debug!(%error, "gateway HTTP connection closed");
    }
}

async fn handle(
    mut req: Request<Incoming>,
    peer: SocketAddr,
    state: &Shared,
    scope: &Scope,
    sni: Option<&str>,
) -> Response<Body> {
    state.counters.http_requests.fetch_add(1, Relaxed);
    if req.method() == Method::CONNECT {
        return response(StatusCode::METHOD_NOT_ALLOWED, "CONNECT is unsupported");
    }

    let Some(host_header) = req.headers().get(header::HOST).cloned() else {
        return response(StatusCode::BAD_REQUEST, "Host header is required");
    };
    let Some(name) = host_header
        .to_str()
        .ok()
        .and_then(|host| host.parse::<Authority>().ok())
        .filter(|host| !host.as_str().contains('@'))
        .and_then(|host| normalize_name(host.host()).ok())
    else {
        return response(StatusCode::BAD_REQUEST, "invalid Host header");
    };
    if sni.is_some_and(|sni| sni != name) {
        return response(
            StatusCode::MISDIRECTED_REQUEST,
            "Host does not match TLS server name",
        );
    }
    if let Some(status) = status_endpoint(&req, state, peer) {
        return status;
    }

    let Some(route) = state.route(&name) else {
        state.counters.no_route_requests.fetch_add(1, Relaxed);
        return response(StatusCode::NOT_FOUND, format!("no route for {name}"));
    };
    let (Some(upstream), Some(pool)) = (&route.entry.route.upstream, &route.upstreams) else {
        state.counters.no_route_requests.fetch_add(1, Relaxed);
        return response(
            StatusCode::NOT_FOUND,
            format!("no HTTP upstream for {name}"),
        );
    };
    let path = req.uri().path_and_query().cloned();
    if route.entry.route.tls && sni.is_none() {
        let port = state.endpoints().https.port();
        let authority = if port == 443 {
            name
        } else {
            format!("{name}:{port}")
        };
        let location = format!(
            "https://{authority}{}",
            path.as_ref().map_or("/", |path| path.as_str())
        );
        let mut redirect = response(StatusCode::PERMANENT_REDIRECT, Bytes::new());
        if let Ok(location) = HeaderValue::from_str(&location) {
            redirect.headers_mut().insert(header::LOCATION, location);
        }
        return redirect;
    }
    if !route.entry.route.tls && sni.is_some() {
        return response(
            StatusCode::MISDIRECTED_REQUEST,
            "TLS is disabled for this route",
        );
    }

    let mut uri = Uri::builder()
        .scheme(Scheme::HTTP)
        .authority(upstream.as_str());
    if let Some(path) = path {
        uri = uri.path_and_query(path);
    }
    let Ok(uri) = uri.build() else {
        return response(StatusCode::BAD_REQUEST, "invalid upstream request URI");
    };
    *req.uri_mut() = uri;
    *req.version_mut() = Version::HTTP_11;
    let websocket = is_websocket(req.headers());
    let client_upgrade = websocket.then(|| hyper::upgrade::on(&mut req));
    strip_hop_headers(req.headers_mut(), websocket);
    let headers = req.headers_mut();
    headers.insert(header::HOST, host_header.clone());
    headers.insert("x-forwarded-host", host_header);
    headers.insert(
        "x-forwarded-proto",
        HeaderValue::from_static(if sni.is_some() { "https" } else { "http" }),
    );
    headers.remove("forwarded");
    if let Ok(ip) = HeaderValue::from_str(&peer.ip().to_string()) {
        headers.insert("x-forwarded-for", ip);
    }

    // The client future ends at the response head; the returned body streams afterward.
    let mut upstream = match response_head(pool.request(req), RESPONSE_TIMEOUT).await {
        Ok(upstream) => upstream,
        Err(ResponseHeadError::Upstream(error)) => {
            state.counters.upstream_errors.fetch_add(1, Relaxed);
            tracing::debug!(%error, "gateway upstream request failed");
            return response(StatusCode::BAD_GATEWAY, "upstream request failed");
        }
        Err(ResponseHeadError::Timeout) => {
            state.counters.upstream_errors.fetch_add(1, Relaxed);
            return upstream_timeout_response();
        }
    };
    let upgraded = upstream.status() == StatusCode::SWITCHING_PROTOCOLS;
    if upgraded {
        let Some(client_upgrade) = client_upgrade.filter(|_| is_websocket(upstream.headers()))
        else {
            state.counters.upstream_errors.fetch_add(1, Relaxed);
            return response(
                StatusCode::BAD_GATEWAY,
                "unexpected upstream protocol upgrade",
            );
        };
        state.counters.websocket_upgrades.fetch_add(1, Relaxed);
        let upstream_upgrade = hyper::upgrade::on(&mut upstream);
        scope.spawn(async move {
            if let Ok((client, upstream)) = tokio::try_join!(client_upgrade, upstream_upgrade) {
                let _ = copy_bidirectional(&mut TokioIo::new(client), &mut TokioIo::new(upstream))
                    .await;
            }
        });
    }
    state.counters.proxied_requests.fetch_add(1, Relaxed);
    strip_hop_headers(upstream.headers_mut(), upgraded);
    upstream.map(BodyExt::boxed_unsync)
}

fn upstream_timeout_response() -> Response<Body> {
    response(StatusCode::GATEWAY_TIMEOUT, "upstream response timed out")
}

fn status_endpoint(
    req: &Request<Incoming>,
    state: &Shared,
    peer: SocketAddr,
) -> Option<Response<Body>> {
    let path = req.uri().path();
    let prefix = state.status_prefix.as_deref()?;
    let tail = path.strip_prefix(prefix)?;
    if !tail.is_empty() && !tail.starts_with('/') {
        return None;
    }
    if !peer.ip().is_loopback() {
        return Some(response(StatusCode::FORBIDDEN, "gateway status is local"));
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        return Some(response(
            StatusCode::METHOD_NOT_ALLOWED,
            "gateway status is read-only",
        ));
    }
    let body = match tail {
        "/health" => Ok(br#"{"status":"ok"}"#.to_vec()),
        "/status" | "" | "/" => serde_json::to_vec(&state.status()),
        "/stats" => serde_json::to_vec(&state.status().stats),
        "/routes" => serde_json::to_vec(&state.list()),
        _ => {
            return Some(response(
                StatusCode::NOT_FOUND,
                "unknown gateway status path",
            ))
        }
    };
    Some(match body {
        Ok(body) => {
            let mut response = response(StatusCode::OK, body);
            response.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            response
                .headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            response
        }
        Err(error) => {
            tracing::warn!(%error, "could not encode gateway status");
            response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not encode gateway status",
            )
        }
    })
}

fn is_websocket(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"websocket"))
        && connection_tokens(headers).any(|token| token.eq_ignore_ascii_case("upgrade"))
}

fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',').map(str::trim))
}

fn strip_hop_headers(headers: &mut HeaderMap, websocket: bool) {
    let nominated: Vec<_> = connection_tokens(headers)
        .filter_map(|name| HeaderName::from_bytes(name.as_bytes()).ok())
        .collect();
    for name in nominated {
        headers.remove(name);
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "proxy-connection",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
    if websocket {
        headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
        headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    }
}

fn response(status: StatusCode, message: impl Into<Bytes>) -> Response<Body> {
    let body = Full::new(message.into())
        .map_err(|never| match never {})
        .boxed_unsync();
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn accepts_response_head_after_more_than_the_old_timeout() {
        let result = response_head(
            async {
                tokio::time::sleep(Duration::from_secs(31)).await;
                Ok::<_, Infallible>(StatusCode::OK)
            },
            RESPONSE_TIMEOUT,
        )
        .await;

        assert!(matches!(result, Ok(StatusCode::OK)));
    }

    #[tokio::test(start_paused = true)]
    async fn response_head_timeout_maps_to_gateway_timeout() {
        let result = response_head(
            async {
                tokio::time::sleep(RESPONSE_TIMEOUT + Duration::from_secs(1)).await;
                Ok::<_, Infallible>(())
            },
            RESPONSE_TIMEOUT,
        )
        .await;

        assert!(matches!(result, Err(ResponseHeadError::Timeout)));
        assert_eq!(
            upstream_timeout_response().status(),
            StatusCode::GATEWAY_TIMEOUT
        );
    }
}
