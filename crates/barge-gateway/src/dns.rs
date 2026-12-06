use std::net::Ipv4Addr;
use std::sync::atomic::Ordering::Relaxed;

use hickory_proto::op::{Message, MessageType, OpCode, ResponseCode};
use hickory_proto::rr::{rdata::A, DNSClass, RData, Record, RecordType};
use hickory_proto::serialize::binary::{BinDecodable, BinEncodable};
use tokio::net::UdpSocket;

use crate::host::ReceiveBackoff;
use crate::registration::Shared;

const DNS_UDP_LIMIT: usize = 512;

pub(crate) async fn serve(socket: &UdpSocket, tlds: &[String], state: &Shared) {
    let mut buffer = [0; DNS_UDP_LIMIT + 1];
    let mut backoff = ReceiveBackoff::default();
    loop {
        let (length, peer) = match socket.recv_from(&mut buffer).await {
            Ok(packet) => {
                backoff.reset();
                packet
            }
            Err(error) => {
                backoff.failed("DNS", &error).await;
                continue;
            }
        };
        state.counters.dns_queries.fetch_add(1, Relaxed);
        if length > DNS_UDP_LIMIT {
            continue;
        }
        if let Some((bytes, answered)) = reply(&buffer[..length], tlds, state) {
            if answered {
                state.counters.dns_resolved.fetch_add(1, Relaxed);
            }
            if let Err(error) = socket.send_to(&bytes, peer).await {
                tracing::debug!(%error, "could not send gateway DNS response");
            }
        }
    }
}

fn reply(bytes: &[u8], tlds: &[String], state: &Shared) -> Option<(Vec<u8>, bool)> {
    let request = Message::from_bytes(bytes).ok()?;
    if request.metadata.message_type != MessageType::Query
        || request.metadata.op_code != OpCode::Query
    {
        return None;
    }

    let mut response = Message::response(request.metadata.id, OpCode::Query);
    response.metadata.recursion_desired = request.metadata.recursion_desired;
    response.add_queries(request.queries.iter().cloned());
    let mut claimed = false;
    for query in &request.queries {
        if query.query_class() != DNSClass::IN {
            continue;
        }
        let name = query.name().to_ascii().to_ascii_lowercase();
        let domain = name.trim_end_matches('.');
        let route = state.route(domain);
        let local = tlds.iter().any(|suffix| {
            domain == suffix
                || domain
                    .strip_suffix(suffix)
                    .is_some_and(|prefix| prefix.ends_with('.'))
        });
        if route.is_none() && !local {
            continue;
        }
        claimed = true;
        if query.query_type() == RecordType::A {
            let ttl = if route.is_some() { 1 } else { 10 };
            let address = route
                .and_then(|route| route.entry.tcp_addr)
                .map_or(Ipv4Addr::LOCALHOST, |alias| *alias.ip());
            response.add_answer(Record::from_rdata(
                query.name().clone(),
                ttl,
                RData::A(A(address)),
            ));
        }
    }
    if !claimed {
        response.metadata.response_code = ResponseCode::Refused;
    }
    let answered = !response.answers.is_empty();
    let encoded = response.to_bytes().ok()?;
    if encoded.len() <= DNS_UDP_LIMIT {
        Some((encoded, answered))
    } else {
        let mut truncated = response.truncate();
        truncated.queries.clear();
        Some((truncated.to_bytes().ok()?, false))
    }
}
