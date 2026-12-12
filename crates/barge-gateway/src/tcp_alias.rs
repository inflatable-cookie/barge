use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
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
use crate::{Config, Error, HandoffError, Route};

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
    /// True when this request is known to have created the alias.
    fn ensure(&self, ip: Ipv4Addr) -> io::Result<bool>;
    fn remove(&self, ip: Ipv4Addr) -> io::Result<()>;
}

#[cfg(target_os = "macos")]
#[derive(Debug)]
struct MacosBroker;

#[cfg(target_os = "macos")]
impl AliasBroker for MacosBroker {
    fn ensure(&self, ip: Ipv4Addr) -> io::Result<bool> {
        crate::bind_broker::ensure_tracked_loopback_alias(ip)
    }

    fn remove(&self, ip: Ipv4Addr) -> io::Result<()> {
        crate::bind_broker::remove_loopback_alias(ip)
    }
}

#[derive(Debug, Default)]
pub(crate) struct Aliases {
    listeners: BTreeMap<Key, Listener>,
    broker: Option<Arc<dyn AliasBroker>>,
    // Addresses used by a committed route or confirmed created by this host.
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

    async fn ensure_new_ips(
        &mut self,
        desired: impl Iterator<Item = Ipv4Addr>,
    ) -> Result<(), Error> {
        let Some(broker) = &self.broker else {
            return Ok(());
        };
        let bound = self.bound_ips();
        let requested = desired
            .filter(|ip| *ip != Ipv4Addr::LOCALHOST)
            .collect::<BTreeSet<_>>();
        for &ip in requested.difference(&bound) {
            let broker = broker.clone();
            let created = tokio::task::spawn_blocking(move || broker.ensure(ip))
                .await
                .map_err(io::Error::other)
                .flatten()
                .map_err(|source| Error::Bind {
                    service: "TCP loopback alias",
                    address: (ip, 0).into(),
                    source,
                })?;
            if created {
                self.managed_ips.insert(ip);
            }
        }
        Ok(())
    }

    pub(crate) async fn remove_unused_ips(&mut self) {
        let Some(broker) = &self.broker else {
            return;
        };
        let bound = self.bound_ips();
        let unused = self
            .managed_ips
            .difference(&bound)
            .copied()
            .collect::<Vec<_>>();
        for ip in unused {
            let broker = broker.clone();
            let result = tokio::task::spawn_blocking(move || broker.remove(ip))
                .await
                .map_err(io::Error::other)
                .flatten();
            match result {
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
            return Err(
                HandoffError::InvalidOffer("duplicate TCP alias in handoff".to_owned()).into(),
            );
        }
        Ok(())
    }

    pub(crate) async fn prepare<'a, F>(
        &mut self,
        routes: impl Iterator<Item = &'a Route>,
        bind: impl Fn(SocketAddr) -> F,
    ) -> Result<Plan, Error>
    where
        F: Future<Output = io::Result<TcpListener>>,
    {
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
            let listener = bind(address).await.map_err(|source| Error::Bind {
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
        if self.broker.is_some() {
            let bound = self.bound_ips();
            self.managed_ips
                .extend(bound.into_iter().filter(|ip| *ip != Ipv4Addr::LOCALHOST));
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

    const ALIAS_IP: Ipv4Addr = Ipv4Addr::new(127, 1, 0, 9);

    #[derive(Debug)]
    struct FakeBroker {
        present: Mutex<bool>,
        lose_reply: bool,
    }

    impl AliasBroker for FakeBroker {
        fn ensure(&self, ip: Ipv4Addr) -> io::Result<bool> {
            assert_eq!(ip, ALIAS_IP);
            let already_present = std::mem::replace(&mut *self.present.lock().unwrap(), true);
            if self.lose_reply {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            Ok(!already_present)
        }

        fn remove(&self, ip: Ipv4Addr) -> io::Result<()> {
            assert_eq!(ip, ALIAS_IP);
            *self.present.lock().unwrap() = false;
            Ok(())
        }
    }

    fn fixture(present: bool, lose_reply: bool) -> (Aliases, Arc<FakeBroker>) {
        let broker = Arc::new(FakeBroker {
            present: Mutex::new(present),
            lose_reply,
        });
        let aliases = Aliases {
            broker: Some(broker.clone()),
            ..Aliases::default()
        };
        (aliases, broker)
    }

    fn route(name: &str) -> Route {
        Route::tcp_only(
            name,
            crate::TcpAlias {
                bind: SocketAddrV4::new(ALIAS_IP, 0),
                target: "127.0.0.1:12345".to_owned(),
            },
            crate::Owner::new("fixture", "token"),
        )
    }

    // Keep the requested IP in the plan while sharing no interface state with
    // the machine running the test.
    async fn bind_local(_: SocketAddr) -> io::Result<TcpListener> {
        TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await
    }

    #[tokio::test]
    async fn broker_alias_is_kept_until_the_last_listener_is_gone() {
        let (mut aliases, broker) = fixture(true, false);
        let routes = ["first.test", "second.test"].map(route);
        let plan = aliases.prepare(routes.iter(), bind_local).await.unwrap();
        aliases.apply(plan).await;

        let plan = aliases
            .prepare(routes[..1].iter(), bind_local)
            .await
            .unwrap();
        aliases.apply(plan).await;
        aliases.remove_unused_ips().await;
        assert!(*broker.present.lock().unwrap());

        let plan = aliases
            .prepare(std::iter::empty(), bind_local)
            .await
            .unwrap();
        aliases.apply(plan).await;
        aliases.remove_unused_ips().await;
        assert!(!*broker.present.lock().unwrap());
    }

    #[tokio::test]
    async fn failed_bind_only_removes_an_alias_the_broker_confirms_it_created() {
        for existing in [true, false] {
            let (mut aliases, broker) = fixture(existing, false);
            let route = route("occupied.test");
            let result = aliases
                .prepare(std::iter::once(&route), |_| async {
                    Err(io::Error::from(io::ErrorKind::AddrInUse))
                })
                .await;
            assert!(matches!(
                result,
                Err(Error::Bind { source, .. }) if source.kind() == io::ErrorKind::AddrInUse
            ));
            aliases.remove_unused_ips().await;
            assert_eq!(*broker.present.lock().unwrap(), existing);
        }
    }

    #[tokio::test]
    async fn uncertain_broker_reply_preserves_the_alias() {
        for existing in [true, false] {
            let (mut aliases, broker) = fixture(existing, true);
            let route = route("uncertain.test");
            let result = aliases
                .prepare(std::iter::once(&route), |_| async {
                    panic!("the host must not bind after the broker times out");
                })
                .await;
            assert!(matches!(
                result,
                Err(Error::Bind { source, .. }) if source.kind() == io::ErrorKind::TimedOut
            ));
            aliases.remove_unused_ips().await;
            assert!(*broker.present.lock().unwrap());
        }
    }

    #[tokio::test]
    async fn an_unpublished_listener_does_not_claim_an_existing_alias() {
        let (mut aliases, broker) = fixture(true, false);
        let route = route("unpublished.test");
        let plan = aliases
            .prepare(std::iter::once(&route), bind_local)
            .await
            .unwrap();
        // A save error drops the prepared sockets before applying the plan.
        drop(plan);
        aliases.remove_unused_ips().await;
        assert!(*broker.present.lock().unwrap());
    }
}
