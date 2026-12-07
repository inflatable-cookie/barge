use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::net::SocketAddrV6;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::sign::CertifiedKey;
use serde::{Deserialize, Serialize};
use tokio::net::{lookup_host, TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::{interval, interval_at, timeout, Instant, MissedTickBehavior};
use tokio_util::sync::CancellationToken;

use crate::control::{Message, Rejection, Reply, Request, MAX_FRAME};
use crate::error::invalid;
use crate::host::Scope;
use crate::private_state::{atomic_write, read_file};
use crate::proxy::Upstreams;
use crate::routes::normalize_name;
use crate::stats::Counters;
use crate::tcp_alias::{Aliases, Key};
use crate::tls::Cache;
use crate::{Clock, Config, Endpoints, Error, Owner, Route, RouteEntry, Status, PROTOCOL_VERSION};

const STORE_VERSION: u32 = 1;
const STORE_LIMIT: usize = MAX_FRAME / 2;
const PRUNE_INTERVAL: Duration = Duration::from_secs(3600);
const PROBE_TIMEOUT: Duration = Duration::from_millis(200);

type Table = BTreeMap<String, ActiveRoute>;

#[derive(Clone, Debug)]
pub(crate) struct ActiveRoute {
    pub(crate) entry: RouteEntry,
    pub(crate) certificate: Option<Arc<CertifiedKey>>,
    pub(crate) upstreams: Option<Upstreams>,
}

impl ActiveRoute {
    fn live(&self, now: u64) -> bool {
        self.entry.expires_at_ms.is_none_or(|end| end > now)
    }
}

/// Readers see one publication containing routes, TLS keys and bound aliases.
#[derive(Debug)]
pub(crate) struct Shared {
    table: RwLock<Table>,
    clock: Arc<dyn Clock>,
    endpoints: Endpoints,
    local_tlds: Vec<String>,
    identity: String,
    pub(crate) counters: Counters,
    pub(crate) status_prefix: Option<String>,
}

impl Shared {
    pub(crate) fn new(config: &Config, endpoints: Endpoints) -> Self {
        Self {
            table: RwLock::new(Table::new()),
            clock: config.clock.clone(),
            endpoints,
            local_tlds: config.local_tlds.clone(),
            identity: config.identity.clone(),
            counters: Counters::new(),
            status_prefix: config.status_prefix.clone(),
        }
    }

    fn table(&self) -> RwLockReadGuard<'_, Table> {
        self.table
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn route(&self, name: &str) -> Option<ActiveRoute> {
        self.table()
            .get(name)
            .filter(|route| route.live(millis(self.clock.now())))
            .cloned()
    }

    pub(crate) fn tcp_target(&self, key: &Key) -> Option<String> {
        let now = millis(self.clock.now());
        self.table()
            .values()
            .filter(|route| route.live(now))
            .find_map(|route| {
                let route = &route.entry.route;
                let tcp = route.tcp.as_ref()?;
                (Key::for_route(route).as_ref() == Some(key)).then(|| tcp.target.clone())
            })
    }

    pub(crate) fn list(&self) -> Vec<RouteEntry> {
        let now = millis(self.clock.now());
        self.table()
            .values()
            .filter(|route| route.live(now))
            .map(|route| route.entry.clone())
            .collect()
    }

    pub(crate) fn status(&self) -> Status {
        let now = millis(self.clock.now());
        let table = self.table();
        let mut routes = 0;
        let mut tls_routes = 0;
        let mut aliases = BTreeSet::new();
        for route in table.values().filter(|route| route.live(now)) {
            routes += 1;
            tls_routes += usize::from(route.entry.route.tls);
            aliases.extend(route.entry.tcp_addr);
        }
        Status {
            identity: self.identity.clone(),
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: PROTOCOL_VERSION,
            uptime_secs: self.counters.started.elapsed().as_secs(),
            endpoints: self.endpoints.clone(),
            local_tlds: self.local_tlds.clone(),
            stats: self.counters.snapshot(routes, tls_routes, aliases.len()),
        }
    }

    pub(crate) fn endpoints(&self) -> &Endpoints {
        &self.endpoints
    }

    pub(crate) fn identity(&self) -> &str {
        &self.identity
    }
}

/// Hold the registry between mutations during a listener transfer.
pub(crate) struct Pause {
    pub(crate) ready: oneshot::Sender<Vec<(Key, Arc<TcpListener>)>>,
    pub(crate) resume: oneshot::Receiver<()>,
}

/// Only the elected host loop can mutate the durable state.
#[derive(Debug)]
pub(crate) struct Registry {
    shared: Arc<Shared>,
    scope: Scope,
    proxy_scope: Scope,
    aliases: Aliases,
    certs: Cache,
    store: PathBuf,
    orphan_cert_age: Duration,
    private: bool,
    control_shutdown: bool,
    serving: bool,
    pending_expiry: bool,
}

impl Registry {
    pub(crate) async fn open(
        config: &Config,
        shared: Arc<Shared>,
        scope: Scope,
        proxy_scope: Scope,
        offered_aliases: Option<Aliases>,
    ) -> Result<Self, Error> {
        let preparing_handoff = offered_aliases.is_some();
        let mut registry = Self {
            shared,
            scope,
            proxy_scope,
            aliases: offered_aliases.unwrap_or_default(),
            certs: Cache::open(config.paths.state.join("certs"), config.issuer.clone())?,
            store: config.paths.state.join("routes.json"),
            orphan_cert_age: config.orphan_cert_age,
            private: config.private,
            control_shutdown: config.control_shutdown,
            serving: false,
            pending_expiry: false,
        };
        registry.aliases.use_config(config);
        let mut table = BTreeMap::new();
        let current = registry.shared.clock.now();
        let stored = load(&registry.store)?;
        let mut expired = false;
        for StoredRoute {
            mut route,
            expires_at_ms,
        } in stored
        {
            validate_route(&mut route, config.private)?;
            if route.lease.is_some() != expires_at_ms.is_some() {
                return Err(invalid("stored route lease does not match its expiration"));
            }
            registry.aliases.remember(&route);
            if expires_at_ms.is_some_and(|end| end <= millis(current)) {
                expired = true;
                continue;
            }
            let name = route.name.clone();
            let active = registry.prepare(route, expires_at_ms).await?;
            if table.insert(name.clone(), active).is_some() {
                return Err(invalid(format!("duplicate stored name {name}")));
            }
        }
        // The donor still owns durable routes while a successor prepares.
        registry
            .publish(table, expired && !preparing_handoff)
            .await?;
        registry.pending_expiry = expired && preparing_handoff;
        if !preparing_handoff {
            registry.prune();
        }
        Ok(registry)
    }

    pub(crate) async fn run(
        &mut self,
        mut incoming: mpsc::Receiver<Message>,
        mut pauses: mpsc::Receiver<Pause>,
        stop: &CancellationToken,
        idle_grace: Option<Duration>,
    ) {
        self.serving = true;
        self.aliases
            .start(&self.shared, &self.scope, &self.proxy_scope);
        let mut expiry = interval(Duration::from_secs(1));
        expiry.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut prune = interval_at(Instant::now() + PRUNE_INTERVAL, PRUNE_INTERVAL);
        prune.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut empty_since = None;
        loop {
            if stop.is_cancelled() {
                return;
            }
            let idle_deadline = idle_grace.and_then(|grace| {
                let now = millis(self.shared.clock.now());
                if self.shared.table().values().any(|route| route.live(now)) {
                    empty_since = None;
                    None
                } else {
                    empty_since
                        .get_or_insert_with(Instant::now)
                        .checked_add(grace)
                }
            });
            tokio::select! {
                _ = idle_until(idle_deadline) => {
                    stop.cancel();
                    return;
                }
                _ = stop.cancelled() => return,
                Some(pause) = pauses.recv() => {
                    if pause.ready.send(self.aliases.offer()).is_ok() {
                        tokio::select! {
                            _ = stop.cancelled() => return,
                            _ = pause.resume => {}
                        }
                    }
                }
                message = incoming.recv() => {
                    let Some(message) = message else { return };
                    let result = self.execute(message.request).await.map_err(Rejection::from);
                    let _ = message.reply.send(result);
                }
                _ = expiry.tick() => {
                    self.aliases.remove_unused_ips().await;
                    if let Err(error) = self.expire().await {
                        tracing::warn!(%error, "could not persist expired gateway leases");
                    }
                }
                _ = prune.tick() => self.prune(),
            }
        }
    }

    async fn execute(&mut self, request: Request) -> Result<Reply, Error> {
        // Readers already filter expired leases. A failed store write must
        // leave status available while the periodic expiry task retries.
        if !matches!(
            request,
            Request::List | Request::Status | Request::Stop { .. } | Request::Ping
        ) {
            self.expire().await?;
        }
        match request {
            Request::Register { route } => self.register(*route).await.map(Reply::Route),
            Request::Unregister { name, owner } => {
                self.unregister(&name, &owner).await.map(Reply::Removed)
            }
            Request::Renew { name, owner, lease } => {
                self.renew(&name, &owner, lease).await.map(Reply::Route)
            }
            Request::List => Ok(Reply::Routes(self.shared.list())),
            Request::Status => Ok(Reply::Status(self.shared.status())),
            Request::Stop { identity } => {
                if identity != self.shared.identity {
                    return Err(Error::Remote(format!(
                        "gateway is hosted by {}",
                        self.shared.identity
                    )));
                }
                if !self.control_shutdown {
                    return Err(Error::Remote(format!(
                        "{} does not accept shutdown over the control socket",
                        self.shared.identity
                    )));
                }
                Ok(Reply::Stopping)
            }
            Request::Ping => Ok(Reply::Pong),
        }
    }

    async fn register(&mut self, mut route: Route) -> Result<RouteEntry, Error> {
        validate_route(&mut route, self.private)?;
        let mut table = self.shared.table().clone();
        if let Some(existing) = table.get(&route.name) {
            check_takeover(&existing.entry.route, &route.owner).await?;
        }
        let name = route.name.clone();
        let mut active = self.prepare(route, None).await?;
        active.entry.expires_at_ms = expiration(self.shared.clock.now(), active.entry.route.lease)?;
        table.insert(name.clone(), active);
        self.publish(table, true).await?;
        self.lookup(&name)
    }

    async fn unregister(&mut self, name: &str, owner: &Owner) -> Result<bool, Error> {
        let name = normalize_name(name)?;
        let mut table = self.shared.table().clone();
        let Some(active) = table.get(&name) else {
            return Ok(false);
        };
        require_owner(&active.entry.route, owner)?;
        table.remove(&name);
        self.publish(table, true).await?;
        Ok(true)
    }

    async fn renew(
        &mut self,
        name: &str,
        owner: &Owner,
        lease: Duration,
    ) -> Result<RouteEntry, Error> {
        let name = normalize_name(name)?;
        let mut table = self.shared.table().clone();
        let active = table
            .get_mut(&name)
            .ok_or_else(|| Error::NotFound(name.clone()))?;
        require_owner(&active.entry.route, owner)?;
        active.entry.expires_at_ms = expiration(self.shared.clock.now(), Some(lease))?;
        active.entry.route.lease = Some(lease);
        self.publish(table, true).await?;
        self.lookup(&name)
    }

    fn lookup(&self, name: &str) -> Result<RouteEntry, Error> {
        self.shared
            .table()
            .get(name)
            .map(|active| active.entry.clone())
            .ok_or_else(|| Error::NotFound(name.to_owned()))
    }

    async fn prepare(
        &self,
        route: Route,
        expires_at_ms: Option<u64>,
    ) -> Result<ActiveRoute, Error> {
        let certificate = if route.tls {
            Some(
                self.certs
                    .certificate(&route.name, self.shared.clock.now())
                    .await?,
            )
        } else {
            None
        };
        Ok(ActiveRoute {
            upstreams: route
                .upstream
                .as_ref()
                .map(|_| Upstreams::new(self.proxy_scope.clone())),
            certificate,
            entry: RouteEntry {
                route,
                expires_at_ms,
                tcp_addr: None,
            },
        })
    }

    async fn publish(&mut self, table: Table, persist: bool) -> Result<(), Error> {
        let result = self.commit(table, persist).await;
        // During startup or a pending handoff the durable routes can still
        // reference an address with no listener here. Wait until we serve.
        if self.serving {
            self.aliases.remove_unused_ips().await;
        }
        result
    }

    async fn commit(&mut self, mut table: Table, persist: bool) -> Result<(), Error> {
        // Bind first so a failed alias leaves the old route and listener in place.
        let plan = self
            .aliases
            .prepare(
                table.values().map(|active| &active.entry.route),
                TcpListener::bind,
            )
            .await?;
        for active in table.values_mut() {
            active.entry.tcp_addr = plan.address(&active.entry.route);
        }
        let durability = if persist {
            save(&self.store, &table)?
        } else {
            Ok(())
        };
        // Once rename succeeds, the visible table must agree with disk even
        // when the directory sync reports a durability error.
        *self
            .shared
            .table
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = table;
        self.aliases.apply(plan).await;
        if self.serving {
            self.aliases
                .start(&self.shared, &self.scope, &self.proxy_scope);
        }
        Ok(durability?)
    }

    async fn expire(&mut self) -> Result<(), Error> {
        let now = millis(self.shared.clock.now());
        let mut table = {
            let current = self.shared.table();
            if !self.pending_expiry && current.values().all(|route| route.live(now)) {
                return Ok(());
            }
            current.clone()
        };
        table.retain(|_, route| route.live(now));
        self.publish(table, true).await?;
        self.pending_expiry = false;
        Ok(())
    }

    fn prune(&self) {
        let table = self.shared.table();
        if let Err(error) = self.certs.prune(
            |name| table.contains_key(name),
            self.orphan_cert_age,
            self.shared.clock.now(),
        ) {
            tracing::warn!(%error, "could not prune orphan gateway certificates");
        }
    }
}

fn validate_route(route: &mut Route, private: bool) -> Result<(), Error> {
    route.validate()?;
    if private && route.tcp.as_ref().is_some_and(|tcp| tcp.bind.port() != 0) {
        return Err(invalid("private TCP aliases need an ephemeral port"));
    }
    Ok(())
}

fn require_owner(route: &Route, owner: &Owner) -> Result<(), Error> {
    if route.owner.same_claim(owner) {
        Ok(())
    } else {
        Err(conflict(route, "only its owner can withdraw or renew it"))
    }
}

async fn check_takeover(route: &Route, owner: &Owner) -> Result<(), Error> {
    if route.owner.same_claim(owner) || route.owner.checkout_path().is_some_and(checkout_deleted) {
        return Ok(());
    }

    let observation = timeout(PROBE_TIMEOUT, async {
        if let Some(upstream) = &route.upstream {
            probe(upstream).await?;
        }
        if let Some(alias) = &route.tcp {
            probe(&alias.target).await?;
        }
        Ok::<_, String>(())
    })
    .await;

    match observation {
        Ok(Ok(())) => Ok(()),
        Ok(Err(reason)) => Err(conflict(route, &reason)),
        Err(_) => Err(conflict(route, "target liveness probe timed out")),
    }
}

fn checkout_deleted(path: &Path) -> bool {
    // A missing mount can look like a deleted checkout. Require positive
    // evidence that its parent is still present.
    matches!(path.try_exists(), Ok(false)) && path.parent().is_some_and(Path::is_dir)
}

async fn probe(target: &str) -> Result<(), String> {
    // A bracketed host claims to be a numeric IPv6 address. Keep a
    // malformed literal out of DNS and give the competing owner a reason.
    if target.starts_with('[') && target.parse::<SocketAddrV6>().is_err() {
        return Err(format!("cannot resolve {target}: invalid IPv6 address"));
    }
    let mut addresses = lookup_host(target)
        .await
        .map_err(|error| format!("cannot resolve {target}: {error}"))?;
    let Some(first) = addresses.next() else {
        return Err(format!("no addresses for {target}"));
    };
    for address in std::iter::once(first).chain(addresses) {
        match TcpStream::connect(address).await {
            Ok(_) => return Err(format!("target {target} is listening")),
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
            Err(error) => return Err(format!("target {target} liveness is unknown: {error}")),
        }
    }
    Ok(())
}

fn conflict(route: &Route, reason: &str) -> Error {
    Error::Conflict {
        name: route.name.clone(),
        reason: format!("{}: {reason}", route.owner.tool),
    }
}

fn millis(time: SystemTime) -> u64 {
    u64::try_from(
        time.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis(),
    )
    .unwrap_or(u64::MAX)
}

fn expiration(now: SystemTime, lease: Option<Duration>) -> Result<Option<u64>, Error> {
    lease
        .map(|lease| {
            let span = lease.as_nanos().div_ceil(1_000_000);
            let span = u64::try_from(span).map_err(|_| invalid("lease is too long"))?;
            if span == 0 {
                return Err(invalid("lease must be positive"));
            }
            millis(now)
                .checked_add(span)
                .ok_or_else(|| invalid("lease deadline is outside the supported range"))
        })
        .transpose()
}

#[derive(Serialize, Deserialize)]
struct Store {
    version: u32,
    routes: Vec<StoredRoute>,
}

#[derive(Serialize, Deserialize)]
struct StoredRoute {
    route: Route,
    expires_at_ms: Option<u64>,
}

fn load(path: &Path) -> Result<Vec<StoredRoute>, Error> {
    let file = match read_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = vec![];
    file.take((STORE_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > STORE_LIMIT {
        return Err(invalid("route store exceeds its size limit"));
    }
    let data: Store = serde_json::from_slice(&bytes)
        .map_err(|error| invalid(format!("cannot read route store: {error}")))?;
    if data.version != STORE_VERSION {
        return Err(invalid(format!(
            "unsupported route store version {}",
            data.version
        )));
    }
    Ok(data.routes)
}

fn save(path: &Path, table: &Table) -> Result<io::Result<()>, Error> {
    let data = Store {
        version: STORE_VERSION,
        routes: table
            .values()
            .map(|active| StoredRoute {
                route: active.entry.route.clone(),
                expires_at_ms: active.entry.expires_at_ms,
            })
            .collect(),
    };
    let bytes = serde_json::to_vec(&data)
        .map_err(|error| invalid(format!("cannot encode route store: {error}")))?;
    if bytes.len() > STORE_LIMIT {
        return Err(invalid("route store exceeds its size limit"));
    }
    atomic_write(path, &bytes)
}

async fn idle_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
