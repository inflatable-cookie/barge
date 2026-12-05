use std::time::Duration;

use hyper::body::Incoming;
use hyper::{Request, Response};
use hyper_util::client::legacy::{connect::HttpConnector, Client, Error};
use hyper_util::rt::TokioTimer;

use crate::host::Scope;

/// Each route publication has its own HTTP/1 pool. A takeover or upstream
/// change drops that pool while already-started streams finish independently.
#[derive(Clone, Debug)]
pub(crate) struct Upstreams(Client<HttpConnector, Incoming>);

impl Upstreams {
    pub(crate) fn new(scope: Scope) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(Duration::from_secs(5)));
        Self(
            Client::builder(scope)
                .pool_timer(TokioTimer::new())
                .pool_idle_timeout(Duration::from_secs(30))
                .pool_max_idle_per_host(8)
                .build(connector),
        )
    }

    pub(super) async fn request(
        &self,
        request: Request<Incoming>,
    ) -> Result<Response<Incoming>, Error> {
        self.0.request(request).await
    }
}
