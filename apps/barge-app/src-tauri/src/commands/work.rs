//! Work commands: active remote runs, service runs, and container leases.

use std::collections::HashMap;
#[cfg(test)]
use std::path::Path;

use crate::work::{
    read_local, read_services, release_container, renew_service, stop_service, WorkSnapshot,
};

fn build_work_snapshot(
    account: &barge::Barge,
    registry: Result<&barge_machine::Registry, String>,
    urls: &HashMap<String, Vec<String>>,
    gateway_error: Option<String>,
) -> Result<WorkSnapshot, String> {
    let gateway_failed = gateway_error.is_some();
    let (runs, holds, containers) = read_local(account).map_err(|error| error.to_string())?;
    let (services, service_errors, registry_error) = match registry {
        Ok(registry) => match read_services(registry, urls, gateway_failed) {
            Ok((services, errors)) => (services, errors, None),
            Err(error) => (Vec::new(), Vec::new(), Some(error)),
        },
        Err(error) => (Vec::new(), Vec::new(), Some(error)),
    };
    Ok(WorkSnapshot {
        runs,
        holds,
        services,
        service_errors,
        registry_error,
        gateway_error,
        containers,
    })
}

#[cfg(test)]
pub(crate) async fn work_status_in(
    account: &barge::Barge,
    registry: Result<&barge_machine::Registry, String>,
    gateway_control: Result<&Path, String>,
) -> Result<WorkSnapshot, String> {
    let (urls, gateway_error) = match gateway_control {
        Ok(control) => match crate::network::service_urls_result(control).await {
            Ok(urls) => (urls, None),
            Err(error) => (HashMap::new(), Some(error)),
        },
        Err(error) => (HashMap::new(), Some(error)),
    };
    build_work_snapshot(account, registry, &urls, gateway_error)
}

#[tauri::command]
pub async fn work_status() -> Result<WorkSnapshot, String> {
    let (urls, gateway_error) = match barge_gateway::Paths::production() {
        Ok(paths) => match crate::network::service_urls_result(&paths.control).await {
            Ok(urls) => (urls, None),
            Err(error) => (HashMap::new(), Some(error)),
        },
        Err(error) => (HashMap::new(), Some(error.to_string())),
    };
    super::blocking(move || {
        let account = barge::Barge::open_read_only().map_err(|error| error.to_string())?;
        let registry = barge_machine::Registry::discover().map_err(|error| error.to_string());
        build_work_snapshot(
            &account,
            registry.as_ref().map_err(Clone::clone),
            &urls,
            gateway_error,
        )
    })
    .await
}

#[tauri::command]
pub async fn work_service_stop(machine: String, id: String) -> Result<(), String> {
    super::blocking(move || {
        let registry = barge_machine::Registry::discover().map_err(|error| error.to_string())?;
        stop_service(&registry, &machine, &id)
    })
    .await
}

#[tauri::command]
pub async fn work_service_renew(machine: String, id: String) -> Result<(), String> {
    super::blocking(move || {
        let registry = barge_machine::Registry::discover().map_err(|error| error.to_string())?;
        renew_service(&registry, &machine, &id)
    })
    .await
}

#[tauri::command]
pub async fn work_container_release(id: String) -> Result<(), String> {
    super::blocking(move || {
        let account = barge::Barge::open().map_err(|error| error.to_string())?;
        release_container(&account, &id)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    use barge::container::{
        ContainerClass, ContainerLeaseOutcome, ContainerLeaseRequest, ContainerOwner,
    };
    use barge::{testing::TempDir, Barge, FakeOs, ManualClock};
    use barge_machine::{Machine, Registry, SERVICE_LIST_SCHEMA, SERVICE_STATUS_SCHEMA};

    use super::*;

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut data = Vec::new();
        let mut buf = [0_u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                return String::from_utf8_lossy(&data).into_owned();
            }
            data.extend_from_slice(&buf[..n]);
            if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers = String::from_utf8_lossy(&data[..header_end]).into_owned();
        let content_len = headers
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())?
            })
            .unwrap_or(0);
        while data.len() < header_end + content_len {
            let n = stream.read(&mut buf).unwrap_or(0);
            if n == 0 {
                break;
            }
            data.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&data).into_owned()
    }

    fn write_http(stream: &mut std::net::TcpStream, status: &str, body: &str) {
        write!(
            stream,
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            body
        )
        .unwrap();
    }

    fn service_json(id: &str, phase: &str) -> String {
        format!(
            r#"{{"schema":"{SERVICE_STATUS_SCHEMA}","id":"{id}","name":"web","phase":"{phase}","lease_until_unix_ms":9000000,"lease_remaining_ms":300000,"ports":[{{"name":"http","port":3000,"address":"127.0.0.1:41000"}}],"active_tunnels":0,"lease_expired":false}}"#
        )
    }

    fn register_loopback_machine(registry: &Registry, name: &str, port: u16) {
        let machine = Machine::new(name, "127.0.0.1", "00:11:22:33:44:55")
            .unwrap()
            .with_daemon_port(port)
            .unwrap();
        registry.add(machine).unwrap();
    }

    #[test]
    fn work_status_lists_services_and_stop_and_renew_succeed_over_loopback_daemon() {
        let fixture = TempDir::new("work-cmd-loopback").unwrap();
        let state = fixture.child("state");
        let account = Barge::open_read_only_with(
            &state,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1000)),
        )
        .unwrap();
        let registry = Registry::open(fixture.child("reg")).unwrap();

        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        register_loopback_machine(&registry, "linux-pc", port);

        let server = std::thread::spawn(move || {
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().unwrap();
                let req = read_http_request(&mut stream);
                if req.starts_with("GET /v1/services ") {
                    let body = format!(
                        r#"{{"schema":"{SERVICE_LIST_SCHEMA}","max_services":4,"services":[{}]}}"#,
                        service_json("svc-1", "running")
                    );
                    write_http(&mut stream, "200 OK", &body);
                } else if req.starts_with("POST /v1/services/svc-1/renew ") {
                    write_http(&mut stream, "200 OK", &service_json("svc-1", "running"));
                } else if req.starts_with("POST /v1/services/svc-1/stop ") {
                    write_http(&mut stream, "200 OK", &service_json("svc-1", "stopping"));
                } else {
                    write_http(&mut stream, "404 Not Found", r#"{"error":"unexpected"}"#);
                }
            }
        });

        let missing_socket = fixture.child("missing.sock");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let snapshot = runtime
            .block_on(work_status_in(&account, Ok(&registry), Ok(&missing_socket)))
            .unwrap();

        assert_eq!(snapshot.services.len(), 1);
        assert_eq!(snapshot.services[0].id, "svc-1");
        assert_eq!(snapshot.services[0].name, "web");
        assert_eq!(snapshot.services[0].machine, "linux-pc");
        assert_eq!(snapshot.services[0].forward_state, "not_forwarded");
        assert!(snapshot.service_errors.is_empty());
        assert!(snapshot.registry_error.is_none());
        assert!(snapshot.gateway_error.is_none());

        renew_service(&registry, "linux-pc", "svc-1").unwrap();
        stop_service(&registry, "linux-pc", "svc-1").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn work_status_preserves_registry_daemon_and_gateway_errors() {
        let fixture = TempDir::new("work-cmd-errors").unwrap();
        let state = fixture.child("state");
        let account = Barge::open_read_only_with(
            &state,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1000)),
        )
        .unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        // 1. Registry discovery error and gateway discovery error are preserved.
        let snapshot = runtime
            .block_on(work_status_in(
                &account,
                Err("registry corrupt".into()),
                Err("gateway paths invalid".into()),
            ))
            .unwrap();
        assert_eq!(snapshot.registry_error.as_deref(), Some("registry corrupt"));
        assert_eq!(
            snapshot.gateway_error.as_deref(),
            Some("gateway paths invalid")
        );

        // 2. Unreachable daemon populates service_errors, and a live service
        //    with a failed gateway probe gets forward_state = "unknown".
        let registry = Registry::open(fixture.child("reg")).unwrap();
        let dead = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let dead_port = dead.local_addr().unwrap().port();
        drop(dead);
        register_loopback_machine(&registry, "offline-pc", dead_port);

        let live = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let live_port = live.local_addr().unwrap().port();
        register_loopback_machine(&registry, "awake-pc", live_port);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = live.accept().unwrap();
            let _ = read_http_request(&mut stream);
            let body = format!(
                r#"{{"schema":"{SERVICE_LIST_SCHEMA}","max_services":4,"services":[{}]}}"#,
                service_json("svc-2", "running")
            );
            write_http(&mut stream, "200 OK", &body);
        });

        // A regular file at the gateway socket path causes connect to fail.
        let bad_socket = fixture.child("bad.sock");
        std::fs::write(&bad_socket, b"not-a-socket").unwrap();
        let snapshot = runtime
            .block_on(work_status_in(&account, Ok(&registry), Ok(&bad_socket)))
            .unwrap();
        server.join().unwrap();

        assert!(snapshot.gateway_error.is_some());
        assert_eq!(snapshot.service_errors.len(), 1);
        assert_eq!(snapshot.service_errors[0].machine, "offline-pc");
        assert_eq!(snapshot.services.len(), 1);
        assert_eq!(snapshot.services[0].machine, "awake-pc");
        assert_eq!(snapshot.services[0].forward_state, "unknown");
    }

    #[test]
    fn work_service_actions_surface_daemon_refusals() {
        let fixture = TempDir::new("work-cmd-refusal").unwrap();
        let registry = Registry::open(fixture.child("reg")).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        register_loopback_machine(&registry, "linux-pc", port);

        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let _ = read_http_request(&mut stream);
                write_http(
                    &mut stream,
                    "500 Internal Server Error",
                    r#"{"error":"service failed"}"#,
                );
            }
        });

        assert!(renew_service(&registry, "linux-pc", "svc-1").is_err());
        assert!(stop_service(&registry, "linux-pc", "svc-1").is_err());
        server.join().unwrap();
    }

    #[test]
    fn container_release_refuses_active_lease_and_releases_ended_lease() {
        let fixture = TempDir::new("work-cmd-container").unwrap();
        let state = fixture.child("state");
        let checkout = fixture.folder("repo").unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("container-profiles.json"),
            r#"{"profiles":[{"name":"colima","max":2}]}"#,
        )
        .unwrap();

        let account = Barge::open_with(
            &state,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1000)),
        )
        .unwrap();
        let request = ContainerLeaseRequest {
            profile: "colima".into(),
            project: "effigy".into(),
            owner: ContainerOwner::Checkout(checkout),
            class: ContainerClass::Worker,
            hold: true,
            wait: None,
        };
        let ContainerLeaseOutcome::Leased(lease) = account.container_lease(&request).unwrap()
        else {
            panic!("expected container lease");
        };
        let lease_id = lease.id().to_owned();

        // Active lease must be refused and kept intact.
        let refusal = release_container(&account, &lease_id).unwrap_err();
        assert!(refusal.contains("still running"), "unexpected: {refusal}");
        assert_eq!(account.container_status().unwrap().len(), 1);

        // Once the hold is dropped, the lease is ended and can be released.
        drop(lease);
        let status = account.container_status().unwrap();
        assert_eq!(status.len(), 1);
        assert!(status[0].ended.is_some());

        release_container(&account, &lease_id).unwrap();
        assert!(account.container_status().unwrap().is_empty());

        // Unknown lease returns an error.
        assert!(release_container(&account, &lease_id).is_err());
    }
}
