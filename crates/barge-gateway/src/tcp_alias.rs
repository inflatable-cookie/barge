use std::collections::BTreeMap;
use std::io;
use std::net::{SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::host::{receive_with_retry, Scope};
use crate::registration::Shared;
use crate::{Error, Route};

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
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

    pub(crate) fn address(&self) -> SocketAddrV4 {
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
    socket: Arc<TcpListener>,
    task: Option<JoinHandle<()>>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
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
    pub(crate) fn offer(&self) -> Vec<(Key, Arc<TcpListener>)> {
        self.0
            .iter()
            .map(|(key, listener)| (key.clone(), listener.socket.clone()))
            .collect()
    }

    pub(crate) fn adopt(&mut self, key: Key, socket: TcpListener) -> Result<(), Error> {
        let SocketAddr::V4(address) = socket.local_addr()? else {
            return Err(io::Error::other("TCP alias bound an unexpected IPv6 address").into());
        };
        let entry = Listener {
            address,
            socket: Arc::new(socket),
            task: None,
        };
        if self.0.insert(key, entry).is_some() {
            return Err(crate::listener_handoff::invalid("duplicate TCP alias in handoff").into());
        }
        Ok(())
    }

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
            if let Some(active) = self.0.get(&key) {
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

    pub(crate) async fn apply(&mut self, mut plan: Plan) {
        let mut retired = std::mem::take(&mut self.0);
        for (key, address) in plan.addresses {
            if let Some(listener) = plan.new_listeners.remove(&key) {
                self.0.insert(
                    key,
                    Listener {
                        address,
                        socket: Arc::new(listener),
                        task: None,
                    },
                );
            } else if let Some(listener) = retired.remove(&key) {
                self.0.insert(key, listener);
            }
        }
        for task in retired
            .values()
            .filter_map(|listener| listener.task.as_ref())
        {
            task.abort();
        }
        for mut listener in retired.into_values() {
            if let Some(task) = listener.task.take() {
                let _ = task.await;
            }
        }
    }

    pub(crate) fn start(&mut self, shared: &Arc<Shared>, accepts: &Scope, forwards: &Scope) {
        for (key, listener) in &mut self.0 {
            if listener.task.as_ref().is_some_and(JoinHandle::is_finished) {
                listener.task = None;
            }
            listener.task.get_or_insert_with(|| {
                accepts.spawn(accept(
                    listener.socket.clone(),
                    key.clone(),
                    shared.clone(),
                    forwards.clone(),
                ))
            });
        }
    }
}

async fn accept(listener: Arc<TcpListener>, key: Key, shared: Arc<Shared>, forwards: Scope) {
    loop {
        let (inbound, _) = receive_with_retry("TCP alias", || listener.accept()).await;
        if let Some(target) = shared.tcp_target(&key) {
            forwards.spawn(async move {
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
