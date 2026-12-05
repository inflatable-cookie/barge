#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "fixture setup and shutdown failures should fail the integration test"
)]

use std::fs::Permissions;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use barge_gateway::{elect, Client, Config, Election, Endpoints, Host};
use tempfile::TempDir;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

pub(crate) async fn within<T>(future: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(10), future)
        .await
        .expect("private gateway fixture timed out")
}

pub(crate) struct Fixture(TempDir);

impl Fixture {
    pub(crate) fn new() -> Self {
        // Oxide's scratch path can exceed the Unix socket address limit.
        Self(
            tempfile::Builder::new()
                .prefix("barge-gw-")
                .permissions(Permissions::from_mode(0o700))
                .tempdir_in("/tmp")
                .unwrap(),
        )
    }

    pub(crate) fn root(&self) -> &Path {
        self.0.path()
    }

    pub(crate) fn config(&self) -> Config {
        Config::private(self.root())
    }

    pub(crate) async fn start(&self, config: Config) -> Running {
        let Election::Host(host) = within(elect(config)).await.unwrap() else {
            panic!("fixture unexpectedly already has a host");
        };
        Running::start(*host)
    }
}

pub(crate) struct Running {
    stop: Option<oneshot::Sender<()>>,
    host: JoinHandle<()>,
    pub(crate) endpoints: Endpoints,
}

impl Running {
    pub(crate) fn start(host: Host) -> Self {
        let endpoints = host.endpoints().clone();
        let (stop, shutdown) = oneshot::channel();
        let host = tokio::spawn(host.serve(async move {
            let _ = shutdown.await;
        }));
        Self {
            endpoints,
            stop: Some(stop),
            host,
        }
    }

    pub(crate) async fn client(&self) -> Client {
        within(Client::connect(&self.endpoints.control))
            .await
            .unwrap()
    }

    pub(crate) async fn join(mut self) {
        within(&mut self.host).await.unwrap();
    }

    pub(crate) async fn stop(mut self) {
        self.stop.take().unwrap().send(()).unwrap();
        within(&mut self.host).await.unwrap();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.host.abort();
    }
}
