use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::host::{receive_with_retry, Scope};
use crate::registration::Shared;
use crate::{Config, Error, Route};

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

trait AliasBroker: std::fmt::Debug + Send + Sync {
    fn configure(&self, ip: Ipv4Addr, add: bool) -> io::Result<()>;
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct MacosBroker;

#[cfg(target_os = "macos")]
impl AliasBroker for MacosBroker {
    fn configure(&self, ip: Ipv4Addr, add: bool) -> io::Result<()> {
        if add {
            crate::bind_broker::ensure_loopback_alias(ip)
        } else {
            crate::bind_broker::remove_loopback_alias(ip)
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Aliases {
    listeners: BTreeMap<Key, Listener>,
    broker: Option<Arc<dyn AliasBroker>>,
    managed_ips: BTreeSet<Ipv4Addr>,
}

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
    pub(crate) fn use_config(&mut self, _config: &Config) {
        #[cfg(target_os = "macos")]
        if _config.use_bind_broker {
            self.broker = Some(Arc::new(MacosBroker));
        }
    }

    pub(crate) fn remember(&mut self, route: &Route) {
        if let Some(alias) = &route.tcp {
            if self.broker.is_some() && *alias.bind.ip() != Ipv4Addr::LOCALHOST {
                self.managed_ips.insert(*alias.bind.ip());
            }
        }
    }

    async fn configure_ip(&self, ip: Ipv4Addr, add: bool) -> io::Result<()> {
        let Some(broker) = self.broker.clone() else {
            return Ok(());
        };
        tokio::task::spawn_blocking(move || broker.configure(ip, add))
            .await
            .map_err(io::Error::other)?
    }

    async fn ensure_new_ips(
        &mut self,
        desired: impl Iterator<Item = Ipv4Addr>,
    ) -> Result<(), Error> {
        if self.broker.is_none() {
            return Ok(());
        }
        let bound = self.bound_ips();
        let requested = desired
            .filter(|ip| *ip != Ipv4Addr::LOCALHOST)
            .collect::<BTreeSet<_>>();
        for &ip in requested.difference(&bound) {
            // If the broker configures the alias but loses its reply, it
            // still needs to be cleaned up after the failed registration.
            self.managed_ips.insert(ip);
            self.configure_ip(ip, true)
                .await
                .map_err(|source| Error::Bind {
                    service: "TCP loopback alias",
                    address: (ip, 0).into(),
                    source,
                })?;
        }
        Ok(())
    }

    pub(crate) async fn remove_unused_ips(&mut self) {
        let bound = self.bound_ips();
        let unused = self
            .managed_ips
            .difference(&bound)
            .copied()
            .collect::<Vec<_>>();
        for ip in unused {
            match self.configure_ip(ip, false).await {
                Ok(()) => {
                    self.managed_ips.remove(&ip);
                }
                Err(error) => {
                    tracing::warn!(%ip, %error, "could not remove unused gateway loopback alias")
                }
            }
        }
    }

    fn bound_ips(&self) -> BTreeSet<Ipv4Addr> {
        self.listeners
            .keys()
            .map(|key| *key.address().ip())
            .collect()
    }

    pub(crate) fn offer(&self) -> Vec<(Key, Arc<TcpListener>)> {
        self.listeners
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
        if self.listeners.insert(key, entry).is_some() {
            return Err(crate::listener_handoff::invalid("duplicate TCP alias in handoff").into());
        }
        Ok(())
    }

    pub(crate) async fn prepare<'a>(
        &mut self,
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

        self.ensure_new_ips(desired.keys().map(|key| *key.address().ip()))
            .await?;
        let mut addresses = BTreeMap::new();
        let mut new_listeners = BTreeMap::new();
        for key in desired.into_keys() {
            if let Some(active) = self.listeners.get(&key) {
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
        let mut retired = std::mem::take(&mut self.listeners);
        for (key, address) in plan.addresses {
            if let Some(listener) = plan.new_listeners.remove(&key) {
                self.listeners.insert(
                    key,
                    Listener {
                        address,
                        socket: Arc::new(listener),
                        task: None,
                    },
                );
            } else if let Some(listener) = retired.remove(&key) {
                self.listeners.insert(key, listener);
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
        for (key, listener) in &mut self.listeners {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct FakeBroker(Mutex<Vec<(Ipv4Addr, bool)>>);

    impl AliasBroker for FakeBroker {
        fn configure(&self, ip: Ipv4Addr, add: bool) -> io::Result<()> {
            self.0.lock().unwrap().push((ip, add));
            Ok(())
        }
    }

    #[tokio::test]
    async fn broker_alias_is_kept_until_the_last_listener_is_gone() {
        let broker = Arc::new(FakeBroker::default());
        let mut aliases = Aliases {
            broker: Some(broker.clone()),
            ..Aliases::default()
        };
        let ip = Ipv4Addr::new(127, 1, 0, 9);
        let keys = [11111, 11112].map(|port| Key::Fixed(SocketAddrV4::new(ip, port)));
        aliases
            .ensure_new_ips([Ipv4Addr::LOCALHOST, ip, ip].into_iter())
            .await
            .unwrap();
        // The fake broker does not configure the test machine. Give the
        // logical alias keys real, ephemeral sockets on the primary IP.
        for key in &keys {
            let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            aliases.adopt(key.clone(), socket).unwrap();
        }
        aliases.ensure_new_ips([ip].into_iter()).await.unwrap();
        aliases.listeners.remove(&keys[0]);
        aliases.remove_unused_ips().await;
        assert_eq!(*broker.0.lock().unwrap(), vec![(ip, true)]);

        aliases.listeners.remove(&keys[1]);
        aliases.remove_unused_ips().await;
        aliases.remove_unused_ips().await;
        assert_eq!(*broker.0.lock().unwrap(), vec![(ip, true), (ip, false)]);
    }
}
