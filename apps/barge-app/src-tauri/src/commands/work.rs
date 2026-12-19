//! Work commands: active remote runs, service runs, and container leases.

use std::collections::{HashMap, HashSet};
#[cfg(test)]
use std::path::Path;

use crate::work::{
    read_local, read_services, release_container_with_options, renew_service, stop_service,
    ContainerReleasePreview, ReleaseOptions, WorkSnapshot,
};

fn build_work_snapshot(
    account: &barge::Barge,
    registry: Result<&barge_machine::Registry, String>,
    urls: &HashMap<String, Vec<String>>,
    gateway_error: Option<String>,
    skip: &HashSet<String>,
) -> Result<WorkSnapshot, String> {
    let gateway_failed = gateway_error.is_some();
    let (runs, holds, containers) = read_local(account).map_err(|error| error.to_string())?;
    let (services, service_errors, registry_error) = match registry {
        Ok(registry) => match read_services(registry, urls, gateway_failed, skip) {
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
    build_work_snapshot(account, registry, &urls, gateway_error, &HashSet::new())
}

#[tauri::command]
pub async fn work_status(
    state: tauri::State<'_, super::machines::MachineState>,
) -> Result<WorkSnapshot, String> {
    let skip = crate::machines::service_poll_skips(&state.0);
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
            &skip,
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
pub async fn work_container_release_preview(id: String) -> Result<ContainerReleasePreview, String> {
    super::blocking(move || {
        let account = barge::Barge::open().map_err(|error| error.to_string())?;
        crate::work::undetermined_release_preview(&account, &id)
            .map(ContainerReleasePreview::from)
            .map_err(|error| error.to_string())
    })
    .await
}

#[tauri::command]
pub async fn work_container_release(id: String, undetermined: bool) -> Result<(), String> {
    super::blocking(move || {
        let account = barge::Barge::open().map_err(|error| error.to_string())?;
        let options = ReleaseOptions {
            release_undetermined: undetermined,
        };
        release_container_with_options(&account, &id, options).map_err(|error| error.to_string())
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;

    use barge::container::{
        ContainerClass, ContainerLeaseOutcome, ContainerLeaseRequest, ContainerLiveness,
        ContainerOwner,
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
    fn service_poll_deadline_and_offline_skip() {
        let fixture = TempDir::new("service-deadline").unwrap();
        let registry = Registry::open(fixture.child("reg")).unwrap();
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        register_loopback_machine(&registry, "slow", listener.local_addr().unwrap().port());
        register_loopback_machine(&registry, "offline", listener.local_addr().unwrap().port());
        let (release, wait) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request(&mut stream);
            wait.recv().unwrap();
        });
        let started = std::time::Instant::now();
        let (_, errors) = read_services(
            &registry,
            &HashMap::new(),
            false,
            &HashSet::from(["offline".into()]),
        )
        .unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert_eq!(errors.len(), 2);
        assert!(errors
            .iter()
            .any(|error| error.machine == "slow" && error.error.contains("deadline")));
        assert!(errors
            .iter()
            .any(|error| error.machine == "offline" && error.error.contains("Not checked")));
        release.send(()).unwrap();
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
    fn container_release_enforces_teardown_and_retains_lease_on_failure_or_active_stack() {
        use std::sync::Mutex;

        use barge_containers::leases::{
            default_sweep_lock_dir, LeaseError, LeaseRuntime, ObservedContainer, TeardownFailure,
            TeardownOutcome,
        };

        use crate::work::release_container_with_runtime;

        enum TeardownBehavior {
            Ok,
            PartialFailure,
            Error,
        }

        struct FakeRuntime {
            running: Vec<String>,
            behavior: TeardownBehavior,
            calls: Mutex<Vec<(String, String, bool)>>,
        }

        impl LeaseRuntime for FakeRuntime {
            fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
                Ok(self.running.clone())
            }
            fn list_containers(
                &self,
                _profile: &str,
            ) -> Result<Vec<ObservedContainer>, LeaseError> {
                Ok(Vec::new())
            }
            fn teardown_project(
                &self,
                profile: &str,
                project: &str,
                remove_volumes: bool,
            ) -> Result<TeardownOutcome, LeaseError> {
                self.calls.lock().unwrap().push((
                    profile.to_owned(),
                    project.to_owned(),
                    remove_volumes,
                ));
                match self.behavior {
                    TeardownBehavior::Ok => Ok(TeardownOutcome::ok(1)),
                    TeardownBehavior::PartialFailure => Ok(TeardownOutcome::with_failures(
                        0,
                        vec![TeardownFailure::new("web-1", "container still running")],
                    )),
                    TeardownBehavior::Error => Err(LeaseError::runtime("nerdctl timed out")),
                }
            }
        }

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
        let lock_dir = default_sweep_lock_dir(&state);
        let request = ContainerLeaseRequest {
            profile: "colima".into(),
            project: "effigy".into(),
            owner: ContainerOwner::Checkout(checkout.clone()),
            class: ContainerClass::Worker,
            hold: true,
            wait: None,
        };
        let ContainerLeaseOutcome::Leased(lease) = account.container_lease(&request).unwrap()
        else {
            panic!("expected container lease");
        };
        let lease_id = lease.id().to_owned();

        // 1. Active lease must be refused without touching the runtime.
        let runtime_ok = FakeRuntime {
            running: vec!["colima".into()],
            behavior: TeardownBehavior::Ok,
            calls: Mutex::new(Vec::new()),
        };
        let refusal = release_container_with_runtime(&account, &runtime_ok, &lock_dir, &lease_id)
            .unwrap_err();
        assert!(
            refusal.message().contains("still running"),
            "unexpected: {refusal}"
        );
        assert!(runtime_ok.calls.lock().unwrap().is_empty());
        assert_eq!(account.container_status().unwrap().len(), 1);

        // Drop the hold. Its owner is still live, so the lease cannot be released
        // yet: a released hold alone never releases a live owner. Once the owner's
        // checkout is gone the lease ends, and its recorded policy governs teardown.
        drop(lease);
        assert!(account.container_status().unwrap()[0].ended.is_some());
        std::fs::remove_dir_all(&checkout).unwrap();
        let ended = account.container_status().unwrap().remove(0);
        assert_eq!(ended.liveness, ContainerLiveness::Ended);
        let remove_volumes = ended
            .ended
            .expect("ended lease records its ending")
            .remove_volumes;

        // 2. Stopped profile refuses release and retains the reservation.
        let runtime_stopped = FakeRuntime {
            running: Vec::new(),
            behavior: TeardownBehavior::Ok,
            calls: Mutex::new(Vec::new()),
        };
        let stopped_err =
            release_container_with_runtime(&account, &runtime_stopped, &lock_dir, &lease_id)
                .unwrap_err();
        assert!(
            stopped_err.message().contains("not running"),
            "unexpected: {stopped_err}"
        );
        assert!(runtime_stopped.calls.lock().unwrap().is_empty());
        assert_eq!(account.container_status().unwrap().len(), 1);

        // 3. Teardown partial failure retains the reservation.
        let runtime_partial = FakeRuntime {
            running: vec!["colima".into()],
            behavior: TeardownBehavior::PartialFailure,
            calls: Mutex::new(Vec::new()),
        };
        let partial_err =
            release_container_with_runtime(&account, &runtime_partial, &lock_dir, &lease_id)
                .unwrap_err();
        assert!(partial_err.message().contains("container still running"));
        assert_eq!(
            *runtime_partial.calls.lock().unwrap(),
            vec![("colima".into(), "effigy".into(), remove_volumes)]
        );
        assert_eq!(account.container_status().unwrap().len(), 1);

        // 4. Teardown runtime error also retains the reservation.
        let runtime_err = FakeRuntime {
            running: vec!["colima".into()],
            behavior: TeardownBehavior::Error,
            calls: Mutex::new(Vec::new()),
        };
        let err = release_container_with_runtime(&account, &runtime_err, &lock_dir, &lease_id)
            .unwrap_err();
        assert!(err.message().contains("nerdctl timed out"));
        assert_eq!(account.container_status().unwrap().len(), 1);

        // 5. Clean teardown removes the stack under the recorded policy and returns the lease.
        release_container_with_runtime(&account, &runtime_ok, &lock_dir, &lease_id).unwrap();
        assert_eq!(
            *runtime_ok.calls.lock().unwrap(),
            vec![("colima".into(), "effigy".into(), remove_volumes)]
        );
        assert!(account.container_status().unwrap().is_empty());

        // 6. OwnerEnded lease passes remove_volumes = true to teardown before returning.
        let owner_checkout = fixture.folder("gone-repo").unwrap();
        let owner_request = ContainerLeaseRequest {
            profile: "colima".into(),
            project: "gone-proj".into(),
            owner: ContainerOwner::Checkout(owner_checkout.clone()),
            class: ContainerClass::Worker,
            hold: false,
            wait: None,
        };
        let ContainerLeaseOutcome::Leased(owner_lease) =
            account.container_lease(&owner_request).unwrap()
        else {
            panic!("expected owner lease");
        };
        let owner_id = owner_lease.id().to_owned();
        drop(owner_lease);
        std::fs::remove_dir_all(&owner_checkout).unwrap();

        let runtime_owner = FakeRuntime {
            running: vec!["colima".into()],
            behavior: TeardownBehavior::Ok,
            calls: Mutex::new(Vec::new()),
        };
        release_container_with_runtime(&account, &runtime_owner, &lock_dir, &owner_id).unwrap();
        assert_eq!(
            *runtime_owner.calls.lock().unwrap(),
            vec![("colima".into(), "gone-proj".into(), true)]
        );
        assert!(account.container_status().unwrap().is_empty());

        // 7. Unknown lease returns an error.
        assert!(
            release_container_with_runtime(&account, &runtime_ok, &lock_dir, &lease_id).is_err()
        );
    }

    #[test]
    fn container_release_coordinates_with_concurrent_consumer_renewal() {
        use std::sync::{Arc, Barrier, Mutex};
        use std::time::Duration;

        use barge_containers::leases::{
            acquire_container_lease, default_sweep_lock_dir, LeaseAcquireOptions,
            LeaseAcquireOutcome, LeaseError, LeaseRuntime, ObservedContainer, TeardownOutcome,
        };

        use crate::work::release_container_with_runtime;

        struct BlockingTeardownRuntime {
            in_teardown: Arc<Barrier>,
            allow_finish: Arc<Barrier>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl LeaseRuntime for BlockingTeardownRuntime {
            fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
                Ok(vec!["colima".into()])
            }
            fn list_containers(
                &self,
                _profile: &str,
            ) -> Result<Vec<ObservedContainer>, LeaseError> {
                Ok(Vec::new())
            }
            fn teardown_project(
                &self,
                _profile: &str,
                _project: &str,
                _remove_volumes: bool,
            ) -> Result<TeardownOutcome, LeaseError> {
                self.events.lock().unwrap().push("teardown_start");
                self.in_teardown.wait();
                self.allow_finish.wait();
                self.events.lock().unwrap().push("teardown_end");
                Ok(TeardownOutcome::ok(1))
            }
        }

        let fixture = TempDir::new("work-cmd-concurrent-renew").unwrap();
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
        let lock_dir = default_sweep_lock_dir(&state);
        let request = ContainerLeaseRequest {
            profile: "colima".into(),
            project: "effigy".into(),
            owner: ContainerOwner::Checkout(checkout.clone()),
            class: ContainerClass::Worker,
            hold: true,
            wait: None,
        };

        // Case A: Release holds the per-profile sweep lock during teardown while
        // the returning consumer tries to renew concurrently. Renewal must wait
        // until teardown finishes and never run while teardown is in progress.
        // A released hold over a live checkout is never released, so the owner's
        // checkout is gone first and its lease has ended.
        let ContainerLeaseOutcome::Leased(initial) = account.container_lease(&request).unwrap()
        else {
            panic!("expected initial lease");
        };
        let old_id = initial.id().to_owned();
        drop(initial);
        std::fs::remove_dir_all(&checkout).unwrap();

        let in_teardown = Arc::new(Barrier::new(2));
        let allow_finish = Arc::new(Barrier::new(2));
        let events = Arc::new(Mutex::new(Vec::new()));
        let runtime = BlockingTeardownRuntime {
            in_teardown: Arc::clone(&in_teardown),
            allow_finish: Arc::clone(&allow_finish),
            events: Arc::clone(&events),
        };

        let release_state = state.clone();
        let release_lock_dir = lock_dir.clone();
        let release_id = old_id.clone();
        let release_thread = std::thread::spawn(move || {
            let acc = Barge::open_with(
                &release_state,
                Arc::new(FakeOs::new()),
                Arc::new(ManualClock::new(1000)),
            )
            .unwrap();
            release_container_with_runtime(&acc, &runtime, &release_lock_dir, &release_id)
        });

        // Wait until release is inside teardown_project holding the sweep lock.
        in_teardown.wait();

        // A renewal during teardown meets the ended lease. It is refused at once,
        // and it does not run beside the teardown.
        let renew_state = state.clone();
        let renew_lock_dir = lock_dir.clone();
        let renew_req = request.clone();
        let renew_events = Arc::clone(&events);
        let renew_thread = std::thread::spawn(move || {
            let acc = Barge::open_with(
                &renew_state,
                Arc::new(FakeOs::new()),
                Arc::new(ManualClock::new(1000)),
            )
            .unwrap();
            struct IdleRuntime;
            impl LeaseRuntime for IdleRuntime {
                fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
                    Ok(vec!["colima".into()])
                }
                fn list_containers(&self, _: &str) -> Result<Vec<ObservedContainer>, LeaseError> {
                    Ok(Vec::new())
                }
                fn teardown_project(
                    &self,
                    _: &str,
                    _: &str,
                    _: bool,
                ) -> Result<TeardownOutcome, LeaseError> {
                    Ok(TeardownOutcome::ok(0))
                }
            }
            let opts = LeaseAcquireOptions::new(Duration::ZERO, Duration::ZERO)
                .with_lock_dir(renew_lock_dir);
            let outcome = acquire_container_lease(Some(&acc), &IdleRuntime, &renew_req, &opts);
            renew_events.lock().unwrap().push(if outcome.is_err() {
                "renew_refused"
            } else {
                "renew_acquired"
            });
            outcome
        });
        let refusal = match renew_thread.join().unwrap() {
            Ok(_) => panic!("a renewal during teardown is refused"),
            Err(error) => error,
        };
        assert!(refusal.to_string().contains("ended"), "{refusal}");
        assert_eq!(
            *events.lock().unwrap(),
            vec!["teardown_start", "renew_refused"]
        );

        // Let release finish teardown and drop the sweep lock.
        allow_finish.wait();
        release_thread.join().unwrap().unwrap();
        assert_eq!(
            *events.lock().unwrap(),
            vec!["teardown_start", "renew_refused", "teardown_end"]
        );

        // The owner's checkout returns and renews after the release: a fresh lease.
        std::fs::create_dir_all(&checkout).unwrap();
        let after_runtime = CountingRuntime {
            teardowns: Mutex::new(0),
        };
        let opts = LeaseAcquireOptions::new(Duration::ZERO, Duration::ZERO)
            .with_lock_dir(lock_dir.clone());
        let LeaseAcquireOutcome::Leased(renewed_lease) =
            acquire_container_lease(Some(&account), &after_runtime, &request, &opts).unwrap()
        else {
            panic!("expected fresh lease after release");
        };
        assert_ne!(renewed_lease.id(), old_id);
        drop(renewed_lease);

        // Case B: Consumer reacquires the HoldReleased lease first; a later
        // stale release for the old ID must not tear down the renewed project.
        use barge::container::ContainerEndReason;

        let released = account.container_status().unwrap().remove(0);
        assert_eq!(
            released.ended.map(|ending| ending.reason),
            Some(ContainerEndReason::HoldReleased),
            "case B must begin with a released hold"
        );
        let stale_id = released.id;
        struct CountingRuntime {
            teardowns: Mutex<usize>,
        }
        impl LeaseRuntime for CountingRuntime {
            fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
                Ok(vec!["colima".into()])
            }
            fn list_containers(&self, _: &str) -> Result<Vec<ObservedContainer>, LeaseError> {
                Ok(Vec::new())
            }
            fn teardown_project(
                &self,
                _: &str,
                _: &str,
                _: bool,
            ) -> Result<TeardownOutcome, LeaseError> {
                *self.teardowns.lock().unwrap() += 1;
                Ok(TeardownOutcome::ok(0))
            }
        }
        let reacquire_runtime = CountingRuntime {
            teardowns: Mutex::new(0),
        };
        let opts = LeaseAcquireOptions::new(Duration::ZERO, Duration::ZERO)
            .with_lock_dir(lock_dir.clone());
        let LeaseAcquireOutcome::Leased(live_again) =
            acquire_container_lease(Some(&account), &reacquire_runtime, &request, &opts).unwrap()
        else {
            panic!("expected renewed lease");
        };
        assert_ne!(
            live_again.id(),
            stale_id,
            "reacquire must use a fresh lease ID"
        );
        assert_eq!(
            *reacquire_runtime.teardowns.lock().unwrap(),
            0,
            "reacquiring a HoldReleased lease must not tear down its project"
        );

        let stale_release_runtime = CountingRuntime {
            teardowns: Mutex::new(0),
        };
        let err =
            release_container_with_runtime(&account, &stale_release_runtime, &lock_dir, &stale_id)
                .unwrap_err();
        assert!(err.message().contains("was not found") || err.message().contains("renewed"));
        assert_eq!(
            *stale_release_runtime.teardowns.lock().unwrap(),
            0,
            "releasing a stale lease ID must not tear down the renewed project"
        );
        // Live lease remains untouched.
        assert_eq!(account.container_status().unwrap().len(), 1);
        assert_eq!(account.container_status().unwrap()[0].id, live_again.id());
        drop(live_again);
    }

    #[test]
    fn container_release_retries_volume_cleanup_after_containers_are_removed() {
        use std::sync::Mutex;

        use barge_containers::leases::{
            default_sweep_lock_dir, LeaseError, LeaseRuntime, ObservedContainer, TeardownFailure,
            TeardownOutcome,
        };

        use crate::work::release_container_with_runtime;

        /// Simulates a project whose container is removed on attempt 1 while its
        /// volume fails to remove, then on attempt 2 (with 0 containers left)
        /// independently discovers and removes the remaining volume.
        struct StatefulVolumeRuntime {
            containers: Mutex<Vec<String>>,
            volumes: Mutex<Vec<String>>,
            fail_first_volume_rm: Mutex<bool>,
        }

        impl LeaseRuntime for StatefulVolumeRuntime {
            fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
                Ok(vec!["colima".into()])
            }
            fn list_containers(
                &self,
                _profile: &str,
            ) -> Result<Vec<ObservedContainer>, LeaseError> {
                Ok(Vec::new())
            }
            fn teardown_project(
                &self,
                _profile: &str,
                _project: &str,
                remove_volumes: bool,
            ) -> Result<TeardownOutcome, LeaseError> {
                let mut removed = 0;
                let mut containers = self.containers.lock().unwrap();
                removed += containers.len();
                containers.clear();
                drop(containers);

                if remove_volumes {
                    let mut fail_once = self.fail_first_volume_rm.lock().unwrap();
                    let mut volumes = self.volumes.lock().unwrap();
                    if !volumes.is_empty() {
                        if *fail_once {
                            *fail_once = false;
                            return Ok(TeardownOutcome::with_failures(
                                removed,
                                vec![TeardownFailure::new(
                                    volumes[0].clone(),
                                    "volume busy on first attempt",
                                )],
                            ));
                        }
                        removed += volumes.len();
                        volumes.clear();
                    }
                }
                Ok(TeardownOutcome::ok(removed))
            }
        }

        let fixture = TempDir::new("work-cmd-vol-retry").unwrap();
        let state = fixture.child("state");
        let checkout = fixture.folder("gone-repo").unwrap();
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
        let lock_dir = default_sweep_lock_dir(&state);
        let request = ContainerLeaseRequest {
            profile: "colima".into(),
            project: "vol-proj".into(),
            owner: ContainerOwner::Checkout(checkout.clone()),
            class: ContainerClass::Worker,
            hold: false,
            wait: None,
        };
        let ContainerLeaseOutcome::Leased(lease) = account.container_lease(&request).unwrap()
        else {
            panic!("expected lease");
        };
        let lease_id = lease.id().to_owned();
        drop(lease);
        std::fs::remove_dir_all(&checkout).unwrap();

        let runtime = StatefulVolumeRuntime {
            containers: Mutex::new(vec!["vol-proj-db-1".into()]),
            volumes: Mutex::new(vec!["vol-proj_pgdata".into()]),
            fail_first_volume_rm: Mutex::new(true),
        };

        // Attempt 1: container is removed, volume removal fails -> reservation retained.
        let err =
            release_container_with_runtime(&account, &runtime, &lock_dir, &lease_id).unwrap_err();
        assert!(err.message().contains("volume busy on first attempt"));
        assert!(runtime.containers.lock().unwrap().is_empty());
        assert_eq!(runtime.volumes.lock().unwrap().len(), 1);
        assert_eq!(account.container_status().unwrap().len(), 1);

        // Attempt 2: 0 containers remain, volume is rediscovered and removed -> reservation returned.
        release_container_with_runtime(&account, &runtime, &lock_dir, &lease_id).unwrap();
        assert!(runtime.volumes.lock().unwrap().is_empty());
        assert!(account.container_status().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn container_release_through_compose_retains_lease_on_volume_inspect_errors_and_retries() {
        use std::os::unix::fs::PermissionsExt;
        use std::path::PathBuf;

        use barge_containers::compose::{Compose, ComposeSpec};
        use barge_containers::leases::{
            default_sweep_lock_dir, LeaseError, LeaseRuntime, ObservedContainer, TeardownOutcome,
        };
        use barge_containers::Nerdctl;

        use crate::work::release_container_with_runtime;

        struct ComposeFixtureRuntime {
            program: PathBuf,
        }

        impl LeaseRuntime for ComposeFixtureRuntime {
            fn running_profiles(&self) -> Result<Vec<String>, LeaseError> {
                Ok(vec!["colima".into()])
            }

            fn list_containers(
                &self,
                _profile: &str,
            ) -> Result<Vec<ObservedContainer>, LeaseError> {
                Ok(Vec::new())
            }

            fn teardown_project(
                &self,
                _profile: &str,
                project: &str,
                remove_volumes: bool,
            ) -> Result<TeardownOutcome, LeaseError> {
                let nerdctl = Nerdctl::direct().with_program(&self.program);
                let compose = Compose::new(ComposeSpec::new(nerdctl, project, Vec::new()))
                    .map_err(|error| LeaseError::runtime(error.to_string()))?;
                crate::work::teardown_compose_project(&compose, remove_volumes)
            }
        }

        let fixture = TempDir::new("work-cmd-compose-vol").unwrap();
        let state = fixture.child("state");
        let checkout = fixture.folder("gone-repo").unwrap();
        let engine_root = fixture.folder("engine").unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(
            state.join("container-profiles.json"),
            r#"{"profiles":[{"name":"colima","max":2}]}"#,
        )
        .unwrap();

        let program = engine_root.join("fake-nerdctl");
        let script = format!(
            r#"#!/bin/sh
set -eu
root='{}'
case "$*" in
  'ps --all --no-trunc --filter label=com.docker.compose.project=vol-proj --format'*|'ps --all --no-trunc --format'*)
    exit 0
    ;;
  'volume ls --quiet')
    if [ ! -f "$root/volume-removed" ]; then
      printf 'vol-proj_pgdata\n'
    fi
    ;;
  'volume inspect vol-proj_pgdata')
    mode=$(/bin/cat "$root/inspect-mode")
    case "$mode" in
      fail) exit 1 ;;
      malformed) printf '{{not-valid-json' ;;
      ok)
        if [ -f "$root/volume-removed" ]; then
          exit 1
        fi
        printf '[{{"Name":"vol-proj_pgdata","Labels":{{"com.docker.compose.project":"vol-proj"}}}}]'
        ;;
      *) exit 92 ;;
    esac
    ;;
  'volume rm vol-proj_pgdata')
    : > "$root/volume-removed"
    ;;
  *)
    printf 'unexpected nerdctl invocation: %s\n' "$*" >&2
    exit 91
    ;;
esac
"#,
            engine_root.display()
        );
        std::fs::write(&program, script).unwrap();
        let mut perms = std::fs::metadata(&program).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&program, perms).unwrap();

        let account = Barge::open_with(
            &state,
            Arc::new(FakeOs::new()),
            Arc::new(ManualClock::new(1000)),
        )
        .unwrap();
        let lock_dir = default_sweep_lock_dir(&state);
        let request = ContainerLeaseRequest {
            profile: "colima".into(),
            project: "vol-proj".into(),
            owner: ContainerOwner::Checkout(checkout.clone()),
            class: ContainerClass::Worker,
            hold: false,
            wait: None,
        };
        let ContainerLeaseOutcome::Leased(lease) = account.container_lease(&request).unwrap()
        else {
            panic!("expected lease");
        };
        let lease_id = lease.id().to_owned();
        drop(lease);
        std::fs::remove_dir_all(&checkout).unwrap();

        let runtime = ComposeFixtureRuntime { program };

        // Attempt 1: volume inspect fails while the volume is still present -> lease is retained.
        std::fs::write(engine_root.join("inspect-mode"), "fail").unwrap();
        let err =
            release_container_with_runtime(&account, &runtime, &lock_dir, &lease_id).unwrap_err();
        assert!(!err.message().is_empty());
        assert!(!engine_root.join("volume-removed").exists());
        assert_eq!(account.container_status().unwrap().len(), 1);

        // Attempt 2: volume inspect emits malformed JSON -> lease is still retained.
        std::fs::write(engine_root.join("inspect-mode"), "malformed").unwrap();
        let err =
            release_container_with_runtime(&account, &runtime, &lock_dir, &lease_id).unwrap_err();
        assert!(!err.message().is_empty());
        assert!(!engine_root.join("volume-removed").exists());
        assert_eq!(account.container_status().unwrap().len(), 1);

        // Attempt 3: volume inspect succeeds -> owned volume is removed, verified absent, and lease is returned.
        std::fs::write(engine_root.join("inspect-mode"), "ok").unwrap();
        release_container_with_runtime(&account, &runtime, &lock_dir, &lease_id).unwrap();
        assert!(engine_root.join("volume-removed").exists());
        assert!(account.container_status().unwrap().is_empty());
    }
}
