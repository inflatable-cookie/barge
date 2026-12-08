use std::env;
use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::net::SocketAddr as UnixSocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::error::invalid;
use crate::routes::normalize_name;
use crate::{CertificateIssuer, Error, Mkcert};

/// Time source for route leases and certificate retention.
pub trait Clock: std::fmt::Debug + Send + Sync + 'static {
    /// Current wall time. Absolute lease deadlines survive host restarts.
    fn now(&self) -> SystemTime;
}

#[derive(Debug)]
struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Filesystem locations shared by hosts and clients.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Paths {
    /// Persistent, owner-only directory for routes, certificates and endpoints.
    pub state: PathBuf,
    /// Stable lock file. All contenders must use the same path.
    pub lock: PathBuf,
    /// Owner-only Unix control socket.
    pub control: PathBuf,
}

impl Paths {
    /// Use one owner-only directory for runtime and persistent data.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let state = root.into();
        Self {
            lock: state.join("host.lock"),
            control: state.join("control.sock"),
            state,
        }
    }

    /// Per-user lock and socket with durable state in the account state
    /// directory's `gateway` subdirectory (honors `BARGE_STATE_DIR`).
    /// Linux uses `$XDG_RUNTIME_DIR/barge-gateway` (or `/run/user/<uid>` as
    /// the runtime base). macOS uses `/tmp/barge-gateway-<uid>`.
    pub fn production() -> Result<Self, Error> {
        let state = account_state()?.join("gateway");
        let uid = crate::private_state::uid();
        #[cfg(target_os = "linux")]
        let runtime = {
            let runtime = linux_runtime(env::var_os("XDG_RUNTIME_DIR"), uid)?;
            let base = crate::private_state::parent(&runtime)?;
            crate::private_state::check_dir(base).map_err(|error| {
                invalid(format!(
                    "cannot use gateway runtime directory {}: {error}",
                    base.display()
                ))
            })?;
            runtime
        };
        #[cfg(target_os = "macos")]
        let runtime = macos_runtime(uid);
        let mut paths = Self::new(runtime);
        paths.state = state;
        check_control_path(&paths.control)?;
        Ok(paths)
    }

    pub(crate) fn transition_lock(&self) -> PathBuf {
        let mut path = self.lock.as_os_str().to_owned();
        path.push(".transition");
        path.into()
    }

    /// Location of the atomically published [crate::Endpoints] JSON snapshot.
    pub fn snapshot(&self) -> PathBuf {
        self.state.join("endpoints.json")
    }
}

// Keep discovery in step with barge's StateDir. The gateway does not link
// the storage crate; barge-cli tests both entry points in the same environment.
fn account_state() -> Result<PathBuf, Error> {
    let get = |key| {
        env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let state = get("BARGE_STATE_DIR");
    #[cfg(target_os = "linux")]
    let state = state.or_else(|| get("XDG_STATE_HOME").map(|base| base.join("barge")));
    let state = state.or_else(|| {
        get("HOME").map(|home| {
            if cfg!(target_os = "macos") {
                home.join("Library/Application Support/barge")
            } else {
                home.join(".local/state/barge")
            }
        })
    });
    state
        .filter(|path| path.is_absolute())
        .ok_or_else(|| invalid("set BARGE_STATE_DIR or an absolute account state directory"))
}

#[cfg(any(target_os = "linux", test))]
fn linux_runtime(value: Option<std::ffi::OsString>, uid: u32) -> Result<PathBuf, Error> {
    let base = value
        .filter(|value| !value.is_empty())
        .map_or_else(|| PathBuf::from(format!("/run/user/{uid}")), PathBuf::from);
    if !base.is_absolute()
        || base
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        return Err(invalid(
            "XDG_RUNTIME_DIR must be absolute and cannot contain '..'",
        ));
    }
    Ok(base.join("barge-gateway"))
}

#[cfg(any(target_os = "macos", test))]
fn macos_runtime(uid: u32) -> PathBuf {
    PathBuf::from(format!("/tmp/barge-gateway-{uid}"))
}

fn check_control_path(path: &Path) -> Result<(), Error> {
    UnixSocketAddr::from_pathname(path).map_err(|error| {
        invalid(format!(
            "invalid gateway control socket path {}: {error}",
            path.display()
        ))
    })?;
    Ok(())
}

/// Runtime configuration for a gateway host.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
    /// Paths shared between contenders.
    pub paths: Paths,
    /// UDP DNS listener address.
    pub dns_bind: SocketAddr,
    /// Plain HTTP listener address.
    pub http_bind: SocketAddr,
    /// HTTPS listener address.
    pub https_bind: SocketAddr,
    /// DNS suffixes such as `test` or `dev.example.com`. Registered names also resolve.
    pub local_tlds: Vec<String>,
    /// Optional proxy status namespace, such as `/_gateway`.
    pub status_prefix: Option<String>,
    /// Minimum age before an orphaned cached certificate can be removed.
    pub orphan_cert_age: Duration,
    /// Exit after the route table stays empty for this long. Off by default.
    pub idle_grace: Option<Duration>,
    /// Allow a same-user control client naming this host identity to stop it.
    pub control_shutdown: bool,
    /// Label identifying this host to control clients.
    pub identity: String,
    /// Obtain conventional macOS HTTP(S) descriptors from the root broker.
    #[cfg(target_os = "macos")]
    pub use_bind_broker: bool,
    pub(crate) private: bool,
    pub(crate) issuer: Option<Arc<dyn CertificateIssuer>>,
    pub(crate) clock: Arc<dyn Clock>,
}

impl Config {
    /// Configure conventional production addresses with a caller-supplied location.
    /// The caller must arrange permission to bind HTTP and HTTPS ports.
    pub fn new(paths: Paths) -> Self {
        Self {
            paths,
            dns_bind: (Ipv4Addr::LOCALHOST, crate::setup::DNS_PORT).into(),
            http_bind: (Ipv4Addr::LOCALHOST, 80).into(),
            https_bind: (Ipv4Addr::LOCALHOST, 443).into(),
            local_tlds: vec![crate::setup::DEFAULT_SUFFIX.to_owned()],
            status_prefix: None,
            orphan_cert_age: Duration::from_secs(30 * 24 * 3600),
            idle_grace: None,
            control_shutdown: false,
            identity: "barge-gateway".to_owned(),
            #[cfg(target_os = "macos")]
            use_bind_broker: false,
            private: false,
            issuer: Some(Arc::new(Mkcert::default())),
            clock: Arc::new(SystemClock),
        }
    }

    /// Configure an isolated host under a caller-owned temporary state root.
    /// All listeners, including TCP aliases, must use ephemeral loopback binds.
    /// Supply an isolated issuer with [Self::with_issuer] for TLS registration.
    pub fn private(root: impl Into<PathBuf>) -> Self {
        let mut config = Self::new(Paths::new(root));
        let address = (Ipv4Addr::LOCALHOST, 0).into();
        config.dns_bind = address;
        config.http_bind = address;
        config.https_bind = address;
        config.private = true;
        config.issuer = None;
        config
    }

    /// Use the conventional fallback ports where low-port binding is unavailable.
    #[must_use]
    pub fn with_high_ports(mut self) -> Self {
        self.http_bind.set_port(crate::setup::FALLBACK_HTTP_PORT);
        self.https_bind.set_port(crate::setup::FALLBACK_HTTPS_PORT);
        self
    }

    /// Use a caller-provided CA or certificate command.
    #[must_use]
    pub fn with_issuer(mut self, issuer: impl CertificateIssuer) -> Self {
        self.issuer = Some(Arc::new(issuer));
        self
    }

    /// Replace the clock used by the host.
    #[must_use]
    pub fn with_clock(mut self, clock: impl Clock) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    pub(crate) fn validate(&mut self) -> Result<(), Error> {
        for path in [&self.paths.state, &self.paths.lock, &self.paths.control] {
            if !path.is_absolute()
                || path
                    .components()
                    .any(|component| component == std::path::Component::ParentDir)
            {
                return Err(invalid(
                    "gateway paths must be absolute and cannot contain '..'",
                ));
            }
        }
        check_control_path(&self.paths.control)?;
        if self.paths.lock == self.paths.control
            || self.paths.transition_lock() == self.paths.control
        {
            return Err(invalid("lock and control socket need distinct paths"));
        }
        for reserved in ["routes.json", "certs", "endpoints.json"] {
            let slot = self.paths.state.join(reserved);
            for runtime in [
                &self.paths.lock,
                &self.paths.control,
                &self.paths.transition_lock(),
            ] {
                if runtime.starts_with(&slot) || slot.starts_with(runtime) {
                    return Err(invalid("gateway runtime paths overlap a state entry"));
                }
            }
        }
        #[cfg(target_os = "macos")]
        if self.private && self.use_bind_broker {
            return Err(invalid(
                "private mode cannot contact the system bind broker",
            ));
        }
        if self.private {
            if self.paths.lock != self.paths.state.join("host.lock")
                || self.paths.control != self.paths.state.join("control.sock")
            {
                return Err(invalid(
                    "private lock and socket must stay in the private state root",
                ));
            }
            if [self.dns_bind, self.http_bind, self.https_bind]
                .iter()
                .any(|addr| !addr.ip().is_loopback() || addr.port() != 0)
            {
                return Err(invalid(
                    "private gateway listeners need ephemeral loopback addresses",
                ));
            }
        }
        for tld in &mut self.local_tlds {
            *tld = normalize_name(tld)?;
        }
        if let Some(prefix) = &self.status_prefix {
            let normalized = prefix.trim_end_matches('/');
            if !normalized.starts_with('/')
                || !normalized.split('/').skip(1).all(|segment| {
                    !segment.is_empty()
                        && segment != "."
                        && segment != ".."
                        && segment
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
                })
            {
                return Err(invalid("status prefix must be a non-root URL path"));
            }
            self.status_prefix = Some(normalized.to_owned());
        }
        if self.identity.trim().is_empty() {
            return Err(invalid("gateway host identity cannot be empty"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_runtimes_are_per_user_and_enforce_socket_length() {
        assert_eq!(
            linux_runtime(Some("/run/user/1001".into()), 1001).unwrap(),
            Path::new("/run/user/1001/barge-gateway")
        );
        assert_eq!(
            linux_runtime(None, 1002).unwrap(),
            Path::new("/run/user/1002/barge-gateway")
        );
        assert!(linux_runtime(Some("relative".into()), 1001).is_err());
        assert!(linux_runtime(Some("/run/user/../tmp".into()), 1001).is_err());
        assert_ne!(macos_runtime(501), macos_runtime(502));
        assert!(check_control_path(&macos_runtime(501).join("control.sock")).is_ok());
        let long = linux_runtime(Some(format!("/run/{}", "x".repeat(108)).into()), 1001).unwrap();
        assert!(check_control_path(&long.join("control.sock")).is_err());
    }
}
