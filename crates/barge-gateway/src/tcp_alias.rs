use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::host::Scope;
use crate::registration::Shared;
use crate::{Error, Route};

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Key {
    Ephemeral(String, SocketAddrV4),
    Fixed(SocketAddrV4),
}

impl Key {
    pub(crate) fn for_route(route: &Route) -> Option<Self> {
        let address = route.tcp.as_ref()?.bind;
        Some(if address.port() == 0 {
            Self::Ephemeral(route.name.clone(), address)
        } else {
            Self::Fixed(address)
        })
    }

    fn address(&self) -> SocketAddrV4 {
        match self {
            Self::Ephemeral(_, address) | Self::Fixed(address) => *address,
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Aliases(BTreeMap<Key, Listener>);

#[derive(Debug)]
struct Listener {
    address: SocketAddrV4,
    task: JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) struct Plan {
    addresses: BTreeMap<Key, SocketAddrV4>,
    new_listeners: BTreeMap<Key, TcpListener>,
}

impl Plan {
    pub(crate) fn address(&self, route: &Route) -> Option<SocketAddrV4> {
        self.addresses.get(&Key::for_route(route)?).copied()
    }
}

impl Aliases {
    pub(crate) async fn prepare<'a>(
        &self,
        routes: impl Iterator<Item = &'a Route>,
    ) -> Result<Plan, Error> {
        let mut desired = BTreeMap::new();
        for route in routes {
            if let (Some(key), Some(alias)) = (Key::for_route(route), &route.tcp) {
                if let Some((previous, target)) = desired.insert(key, (&route.name, &alias.target))
                {
                    if target != &alias.target {
                        return Err(Error::Conflict {
                            name: route.name.clone(),
                            reason: format!(
                                "TCP address {} is already used by {previous}",
                                alias.bind
                            ),
                        });
                    }
                }
            }
        }

        let mut addresses = BTreeMap::new();
        let mut new_listeners = BTreeMap::new();
        for key in desired.into_keys() {
            if let Some(active) = self.0.get(&key).filter(|active| !active.task.is_finished()) {
                addresses.insert(key, active.address);
                continue;
            }
            let address = key.address().into();
            let listener = TcpListener::bind(address)
                .await
                .map_err(|source| Error::Bind {
                    service: "TCP alias",
                    address,
                    source,
                })?;
            let SocketAddr::V4(bound) = listener.local_addr()? else {
                return Err(io::Error::other("TCP alias bound an unexpected IPv6 address").into());
            };
            addresses.insert(key.clone(), bound);
            new_listeners.insert(key, listener);
        }
        Ok(Plan {
            addresses,
            new_listeners,
        })
    }

    pub(crate) async fn apply(&mut self, mut plan: Plan, shared: &Arc<Shared>, scope: &Scope) {
        let mut retired = std::mem::take(&mut self.0);
        for (key, address) in plan.addresses {
            if let Some(listener) = plan.new_listeners.remove(&key) {
                let task =
                    scope.spawn(accept(listener, key.clone(), shared.clone(), scope.clone()));
                self.0.insert(key, Listener { address, task });
            } else if let Some(listener) = retired.remove(&key) {
                self.0.insert(key, listener);
            }
        }
        for listener in retired.values() {
            listener.task.abort();
        }
        for mut listener in retired.into_values() {
            let _ = (&mut listener.task).await;
        }
    }
}

async fn accept(listener: TcpListener, key: Key, shared: Arc<Shared>, scope: Scope) {
    loop {
        let inbound = match listener.accept().await {
            Ok((inbound, _)) => inbound,
            Err(error) => {
                tracing::warn!(address = %key.address(), %error, "TCP alias accept failed");
                return;
            }
        };
        if let Some(target) = shared.tcp_target(&key) {
            scope.spawn(async move {
                if let Err(error) = forward(inbound, &target).await {
                    tracing::debug!(%error, "TCP alias connection closed");
                }
            });
        }
    }
}

async fn forward(mut inbound: TcpStream, target: &str) -> io::Result<()> {
    let mut outbound = timeout(Duration::from_secs(5), TcpStream::connect(target)).await??;
    copy_bidirectional(&mut inbound, &mut outbound).await?;
    Ok(())
}
