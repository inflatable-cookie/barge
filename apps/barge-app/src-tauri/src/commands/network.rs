//! Network commands: gateway status, install state, routes and service forwards.

use std::path::Path;

use crate::network::{read_snapshot, NetworkSnapshot};

pub(crate) async fn network_status_in(
    paths: &barge_gateway::Paths,
    root: &Path,
) -> NetworkSnapshot {
    read_snapshot(paths, root).await
}

#[tauri::command]
pub async fn network_status() -> Result<NetworkSnapshot, String> {
    let paths = barge_gateway::Paths::production().map_err(|error| error.to_string())?;
    Ok(network_status_in(&paths, Path::new("/")).await)
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::time::Duration;

    use barge::testing::TempDir;
    use barge_gateway::{elect, Client, Config, Election, Owner, Paths, Route, TcpAlias};

    use super::*;

    #[test]
    fn network_status_reads_live_gateway_routes_and_service_forwards() {
        let fixture = TempDir::new("net-live").unwrap();
        let root = fixture.folder("root").unwrap();
        let checkout = fixture.folder("effigy").unwrap();

        // Unix domain socket paths on macOS must stay under SUN_LEN (104 bytes),
        // so keep the gateway runtime directory short inside TMPDIR.
        let temp_root = std::env::var_os("NUCLEUS_TEST_TMPDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let gw_dir = temp_root.join(format!("bgw-{}", std::process::id()));
        struct CleanDir(std::path::PathBuf);
        impl Drop for CleanDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _clean = CleanDir(gw_dir.clone());
        let _ = std::fs::remove_dir_all(&gw_dir);

        let mut config = Config::private(&gw_dir);
        config.identity = "barge".to_owned();
        let paths = config.paths.clone();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let Election::Host(host) = elect(config).await.unwrap() else {
                panic!("expected fresh gateway host");
            };
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let serve_task = tokio::spawn(async move {
                host.serve(async {
                    let _ = shutdown_rx.await;
                })
                .await;
            });

            let mut client = Client::connect(&paths.control).await.unwrap();
            let effigy_route = Route::new(
                "effigy.test",
                "127.0.0.1:4173",
                Owner::new("effigy", "effigy-main").with_checkout(&checkout),
            );
            client.register(effigy_route).await.unwrap();

            let tcp_route = Route::tcp_only(
                "pg.effigy.test",
                TcpAlias {
                    bind: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
                    target: "127.0.0.1:15432".into(),
                },
                Owner::new("effigy", "effigy-pg"),
            );
            client.register(tcp_route).await.unwrap();

            let mut forward_route = Route::new(
                "web.linux-pc.test",
                "127.0.0.1:51842",
                Owner::new("barge", "svc-1"),
            );
            forward_route.lease = Some(Duration::from_secs(60));
            client.register(forward_route).await.unwrap();

            let snapshot = network_status_in(&paths, &root).await;
            assert!(snapshot.gateway.running);
            assert!(snapshot.gateway.hosted_by_barge);
            assert_eq!(snapshot.gateway.identity.as_deref(), Some("barge"));
            assert_eq!(snapshot.gateway.pid, Some(std::process::id()));
            assert!(snapshot.gateway.dns.is_some());
            assert!(snapshot.gateway.http.is_some());
            assert!(snapshot.gateway.https.is_some());
            assert_eq!(snapshot.gateway.route_count, 3);
            assert_eq!(snapshot.gateway.tcp_listener_count, 1);
            assert!(snapshot.gateway.error.is_none());

            assert_eq!(snapshot.routes.len(), 3);
            let effigy = snapshot
                .routes
                .iter()
                .find(|r| r.name == "effigy.test")
                .unwrap();
            assert_eq!(effigy.owner_tool, "effigy");
            assert_eq!(
                effigy.checkout.as_deref(),
                Some(checkout.to_string_lossy().as_ref())
            );
            let tcp = snapshot
                .routes
                .iter()
                .find(|r| r.name == "pg.effigy.test")
                .unwrap();
            assert!(tcp.tcp_bind.is_some());
            assert_eq!(tcp.tcp_target.as_deref(), Some("127.0.0.1:15432"));

            assert_eq!(snapshot.forwards.len(), 1);
            assert_eq!(snapshot.forwards[0].route_name, "web.linux-pc.test");
            assert_eq!(snapshot.forwards[0].service_id, "svc-1");
            assert_eq!(snapshot.forwards[0].upstream, "127.0.0.1:51842");

            let _ = shutdown_tx.send(());
            let _ = serve_task.await;
        });
    }

    #[test]
    fn network_status_reports_gateway_error_when_socket_cannot_be_connected() {
        let fixture = TempDir::new("net-err").unwrap();
        let state = fixture.folder("state").unwrap();
        let root = fixture.folder("root").unwrap();
        let paths = Paths::new(&state);
        std::fs::write(&paths.control, b"not-a-socket").unwrap();

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let snapshot = runtime.block_on(network_status_in(&paths, &root));
        assert!(!snapshot.gateway.running);
        assert!(snapshot.gateway.error.is_some());
    }
}
