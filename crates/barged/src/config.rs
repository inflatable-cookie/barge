//! The daemon's configuration: which networks it serves, the address for each,
//! where its state lives, and which tailnet callers may control it.
//!
//! Three shapes are accepted (docs/knowledge/machines.md, "Protocol and trust"):
//!
//! - **LAN only:** `listen` is the LAN address and `mode` is `lan`.
//! - **Tailnet only:** no `mode` (or `mode` `tailscale`) and no `tailscale`
//!   block. `listen` is the tailnet address and `allowed_nodes` is required.
//!   This is the shape every existing Tailscale config has.
//! - **Both:** `listen` is the LAN address and a `tailscale` block names the
//!   tailnet listener. The recommended shape: a paired client reaches the
//!   machine on either network with the same credentials.
//!
//! `listen` is one address. A wildcard (`0.0.0.0` or `::`) is refused unless
//! `allow_wildcard` is true, the opt-in for a LAN install that listens on every
//! interface.

use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use barge::run::RunMode;
use serde::{Deserialize, Serialize};

use crate::runs::private::PrivatePaths;
use crate::{Error, Result};

/// Where tailscaled's local API socket lives on a Linux install.
pub const DEFAULT_TAILSCALE_SOCKET: &str = "/var/run/tailscale/tailscaled.sock";
/// Default retention period for completed remote-run logs (7 days).
pub const DEFAULT_RUN_LOG_RETENTION_S: u64 = 7 * 24 * 60 * 60;
/// Default cap on the total bytes a run may declare as outputs (1 GiB).
pub const DEFAULT_RUN_OUTPUTS_MAX_BYTES: u64 = 1 << 30;
/// Default cap on a shallow seed pack (512 MiB).
pub const DEFAULT_RUN_MAX_SEED_BYTES: u64 = 512 << 20;
/// Default linger after the last remote run (10 minutes).
pub const DEFAULT_KEEP_AWAKE_AFTER_S: u64 = 10 * 60;
/// Maximum configured linger after the last remote run (1 hour).
pub const MAX_KEEP_AWAKE_AFTER_S: u64 = 60 * 60;
/// Default idle time before the daemon hands idle suspend back to the desktop
/// after its last keep-awake lock drops (15 minutes, matching the default
/// desktop idle delay on Bazzite).
pub const DEFAULT_IDLE_SUSPEND_AFTER_S: u64 = 15 * 60;
/// Maximum configured idle time before the hand-back (24 hours).
pub const MAX_IDLE_SUSPEND_AFTER_S: u64 = 24 * 60 * 60;
/// Default cap on total bytes fetched for git submodules in one run (2 GiB).
pub const DEFAULT_RUN_MAX_SUBMODULE_BYTES: u64 = 2 << 30;
/// GitHub hosts whose SSH dependency URLs are rewritten to HTTPS for runs.
pub const DEFAULT_RUN_GIT_HTTPS_REWRITE_HOSTS: &[&str] = &["github.com"];
/// Default maximum age (in seconds) of a presence file before it is treated as
/// stale (two missed 5-minute heartbeats).
pub const DEFAULT_PRESENCE_MAX_AGE_S: u64 = 600;

/// `barged`'s config document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The address `barged` binds on its LAN, or on the tailnet when the
    /// config names no LAN half (see [`Config::serving`]).
    pub listen: SocketAddr,
    /// Display name advertised over mDNS in LAN mode; defaults to the hostname.
    #[serde(default)]
    pub name: Option<String>,
    /// `lan` for a LAN-only daemon. Absent or `tailscale` means the tailnet
    /// shape, which is the default for existing configs.
    #[serde(default)]
    pub mode: Option<AuthMode>,
    /// Directory where `barged` keeps its machine ID and paired clients list.
    #[serde(default)]
    pub state_dir: Option<PathBuf>,
    /// Legacy shared key file; migrated into the per-client list on first start.
    #[serde(default)]
    pub key_file: Option<PathBuf>,
    /// Refuse new v1 pairing requests after all pairing clients support v2.
    #[serde(default)]
    pub refuse_legacy_pairing: bool,
    /// Read a LAN request body only once its signed digest is verified. Turn
    /// on after every client sends one; older clients are refused.
    #[serde(default)]
    pub refuse_unsigned_bodies: bool,
    /// Permit a wildcard `listen` address, which binds every interface.
    #[serde(default)]
    pub allow_wildcard: bool,
    /// Tailnet node identities allowed to call, in the tailnet-only shape. A
    /// node matches by stable ID (`n1234ABCD`) or by its MagicDNS name. With a
    /// `tailscale` block the list lives in that block instead.
    #[serde(default)]
    pub allowed_nodes: Vec<String>,
    /// Tailscaled's local API socket, used for `whois` and status.
    #[serde(default = "default_tailscale_socket")]
    pub tailscale_socket: PathBuf,
    /// The tailnet listener of the combined shape.
    #[serde(default)]
    pub tailscale: Option<TailscaleConfig>,
    /// Extra names this machine answers to, beyond its host name, local
    /// suffixes and tailnet name. A request naming any other `Host` is refused.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// The local control socket where a pairing is approved on this machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlConfig>,
    /// Opaque labels advertised in opt-in machine state and run results.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    /// Remote platform run execution settings; disabled by default.
    #[serde(default)]
    pub runs: RunsConfig,
    /// Power behavior for the daemon.
    #[serde(default)]
    pub power: PowerConfig,
    /// Optional directory of desktop user presence files (for managed mode).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceConfig>,
    /// Directory of the loaded config file (not serialized).
    #[serde(skip)]
    config_dir: Option<PathBuf>,
}

/// The local control socket (`control` block in `config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlConfig {
    /// Where the socket goes; defaults to `control.sock` in the state
    /// directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub socket: Option<PathBuf>,
    /// The desktop account that may approve besides the daemon's own, on a
    /// managed host. Needs `socket` in a directory that account can reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

/// The control socket the daemon serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ControlSettings {
    pub(crate) socket: PathBuf,
    pub(crate) owner: Option<u32>,
    /// Whether the config asked for it, so failing to serve it stops startup.
    pub(crate) configured: bool,
}

/// Configuration for reading desktop user presence files (`presence` block in
/// `config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresenceConfig {
    /// Directory containing `<user>.json` presence files published by
    /// `barged presence`.
    pub dir: PathBuf,
    /// Maximum age in seconds of a presence file's `refreshed_at_unix_ms`
    /// before it is treated as stale and unknown (default 600s).
    #[serde(default = "default_presence_max_age_s")]
    pub max_age_s: u64,
}

fn default_presence_max_age_s() -> u64 {
    DEFAULT_PRESENCE_MAX_AGE_S
}

/// Power behavior (`power` block in `config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PowerConfig {
    /// Seconds to keep the machine awake after the last remote run ends.
    /// Defaults to 600; zero disables the linger, and the maximum is 3600.
    #[serde(default = "default_keep_awake_after_s")]
    pub keep_awake_after_s: u64,
    /// Seconds the desk must be idle before `barged` suspends the machine
    /// itself once its last keep-awake lock drops. Absent follows
    /// [`DEFAULT_IDLE_SUSPEND_AFTER_S`]; zero disables the hand-back, and the
    /// maximum is 86400.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_suspend_after_s: Option<u64>,
}

impl PowerConfig {
    /// The idle time the hand-back waits for, with the default applied.
    pub fn idle_suspend_after_s(&self) -> u64 {
        self.idle_suspend_after_s
            .unwrap_or(DEFAULT_IDLE_SUSPEND_AFTER_S)
    }
}

impl Default for PowerConfig {
    fn default() -> Self {
        Self {
            keep_awake_after_s: DEFAULT_KEEP_AWAKE_AFTER_S,
            idle_suspend_after_s: None,
        }
    }
}

fn default_keep_awake_after_s() -> u64 {
    DEFAULT_KEEP_AWAKE_AFTER_S
}

pub(crate) const DEFAULT_MAX_SERVICES: u32 = 2;
pub(crate) const DEFAULT_SERVICE_TTL_S: u64 = 3600;
const DEFAULT_MAX_SERVICE_TTL_S: u64 = 24 * 3600;
const DEFAULT_MAX_SERVICE_TUNNELS: u16 = 64;

const fn default_max_services() -> u32 {
    DEFAULT_MAX_SERVICES
}

const fn default_max_service_ttl_s() -> u64 {
    DEFAULT_MAX_SERVICE_TTL_S
}

const fn default_max_service_tunnels() -> u16 {
    DEFAULT_MAX_SERVICE_TUNNELS
}

/// How native runs (those without a container image) are isolated from
/// barged's own authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunIsolation {
    /// Native runs are barged's direct children, with its account and authority.
    None,
    /// Each native run is a systemd user transient unit that hides barged's
    /// state, control socket and config, the barge registry directory and the
    /// user-manager sockets. Linux only.
    Unit,
}

fn default_run_isolation_for_platform(is_linux: bool) -> RunIsolation {
    if is_linux {
        RunIsolation::Unit
    } else {
        RunIsolation::None
    }
}

fn default_run_isolation() -> RunIsolation {
    default_run_isolation_for_platform(cfg!(target_os = "linux"))
}

impl Default for RunIsolation {
    fn default() -> Self {
        default_run_isolation()
    }
}

/// Configuration for remote platform runs (`runs` block in `config.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunsConfig {
    /// Whether remote run endpoints are enabled. Off by default.
    #[serde(default)]
    pub enabled: bool,
    /// Required when remote runs are enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<RunMode>,
    /// Name of the registered Barge volume where mirrors, build areas and logs
    /// live. Required when `enabled` is true.
    #[serde(default)]
    pub volume: Option<String>,
    /// Optional override for Barge's account state directory.
    #[serde(default)]
    pub barge_state_dir: Option<PathBuf>,
    /// How long to retain completed run logs, in seconds (default 7 days).
    /// Declared outputs are retained and pruned with their run's log.
    #[serde(default = "default_run_log_retention_s")]
    pub log_retention_s: u64,
    /// Concurrent services. Zero disables services.
    #[serde(default = "default_max_services")]
    pub max_services: u32,
    /// Maximum service lease in seconds. The default lease is capped by it.
    #[serde(default = "default_max_service_ttl_s")]
    pub max_service_ttl_s: u64,
    /// Concurrent TCP tunnels per service. Zero disables tunnelling.
    #[serde(default = "default_max_service_tunnels")]
    pub max_service_tunnels: u16,
    /// The largest total of collected output bytes one run may declare, in
    /// bytes (default 1 GiB). A request asking for more is refused.
    #[serde(default = "default_run_outputs_max_bytes")]
    pub outputs_max_bytes: u64,
    /// Largest shallow seed pack accepted in bytes. Zero disables seeding.
    #[serde(default = "default_run_max_seed_bytes")]
    pub max_seed_bytes: u64,
    /// Largest total bytes fetched across all submodules in one run (default 2 GiB).
    #[serde(default = "default_run_max_submodule_bytes")]
    pub max_submodule_bytes: u64,
    /// Rewrite SSH Git URLs for these hosts to anonymous HTTPS for run commands.
    /// Absent defaults to `true` in `managed` mode and `false` in `workstation`
    /// mode (unless `git_https_rewrite_hosts` is set explicitly).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_https_rewrite: Option<bool>,
    /// Git hosts rewritten when `git_https_rewrite` is enabled.
    /// Absent defaults to `["github.com"]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_https_rewrite_hosts: Option<Vec<String>>,
    /// Optional local podman image reference (for example
    /// `localhost/barge-run:fedora45`) for runs without a named profile.
    #[serde(default)]
    pub image: Option<String>,
    /// Operator-allowlisted profile names and their local Podman image references.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub images: BTreeMap<String, String>,
    /// Fixed environment for remote run phases. Overrides caller values.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Host paths exposed to version 2 containers.
    #[serde(default)]
    pub mounts: Vec<barge_machine::RunMount>,
    /// Isolation for native runs: `"unit"` by default on Linux, `"none"`
    /// elsewhere; `"unit"` is Linux only.
    #[serde(default = "default_run_isolation")]
    pub isolation: RunIsolation,
}

impl Default for RunsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: None,
            volume: None,
            barge_state_dir: None,
            log_retention_s: DEFAULT_RUN_LOG_RETENTION_S,
            max_services: DEFAULT_MAX_SERVICES,
            max_service_ttl_s: DEFAULT_MAX_SERVICE_TTL_S,
            max_service_tunnels: DEFAULT_MAX_SERVICE_TUNNELS,
            outputs_max_bytes: DEFAULT_RUN_OUTPUTS_MAX_BYTES,
            max_seed_bytes: DEFAULT_RUN_MAX_SEED_BYTES,
            max_submodule_bytes: DEFAULT_RUN_MAX_SUBMODULE_BYTES,
            git_https_rewrite: None,
            git_https_rewrite_hosts: None,
            image: None,
            images: BTreeMap::new(),
            env: BTreeMap::new(),
            mounts: Vec::new(),
            isolation: default_run_isolation(),
        }
    }
}

fn default_run_log_retention_s() -> u64 {
    DEFAULT_RUN_LOG_RETENTION_S
}

fn default_run_outputs_max_bytes() -> u64 {
    DEFAULT_RUN_OUTPUTS_MAX_BYTES
}

fn default_run_max_seed_bytes() -> u64 {
    DEFAULT_RUN_MAX_SEED_BYTES
}

fn default_run_max_submodule_bytes() -> u64 {
    DEFAULT_RUN_MAX_SUBMODULE_BYTES
}

/// The tailnet half of a combined config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TailscaleConfig {
    /// Where the tailnet listener binds: `"auto"` for this node's tailnet IPv4
    /// address on the LAN port, or an explicit `"addr:port"`.
    pub listen: TailnetListen,
    /// Tailnet nodes allowed to call without a paired client's credentials.
    /// May be empty: paired clients need no entry here.
    #[serde(default)]
    pub allowed_nodes: Vec<String>,
    /// Tailscaled's socket, when it differs from the top-level `tailscale_socket`.
    #[serde(default)]
    pub socket: Option<PathBuf>,
}

/// Where the tailnet listener binds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum TailnetListen {
    /// This node's tailnet IPv4 address, asked of tailscaled, on the LAN port.
    Auto,
    /// A fixed address.
    Addr(SocketAddr),
}

impl TryFrom<String> for TailnetListen {
    type Error = String;

    fn try_from(value: String) -> std::result::Result<Self, Self::Error> {
        if value.trim() == "auto" {
            return Ok(Self::Auto);
        }
        value
            .trim()
            .parse::<SocketAddr>()
            .map(Self::Addr)
            .map_err(|_| {
                format!("tailscale.listen must be \"auto\" or an address and port, not {value:?}")
            })
    }
}

impl From<TailnetListen> for String {
    fn from(value: TailnetListen) -> Self {
        match value {
            TailnetListen::Auto => "auto".to_string(),
            TailnetListen::Addr(addr) => addr.to_string(),
        }
    }
}

/// The networks a config serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Serving {
    /// The LAN only: pairing, discovery and HMAC-authenticated clients.
    Lan,
    /// The tailnet only: callers identified by `whois` and the allowlist.
    Tailnet,
    /// Both: the LAN listener and the tailnet listener serve the same state.
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AuthMode {
    #[default]
    Tailscale,
    Lan,
}

fn default_tailscale_socket() -> PathBuf {
    PathBuf::from(DEFAULT_TAILSCALE_SOCKET)
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let bytes = fs::read(path).map_err(|error| {
            Error::new(format!("cannot read config {}: {error}", path.display()))
        })?;
        let mut config = Self::parse(&bytes)
            .map_err(|error| Error::new(format!("in config {}: {error}", path.display())))?;
        let dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        config.config_dir = Some(dir.to_path_buf());
        config.validate_mounts(true)?;
        Ok(config)
    }

    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let config: Self = serde_json::from_slice(bytes)
            .map_err(|error| Error::new(format!("cannot parse config: {error}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Directory containing the loaded config file, if loaded from disk.
    pub fn config_dir(&self) -> Option<&Path> {
        self.config_dir.as_deref()
    }

    /// Override the config directory (used by tests that parse config bytes in memory).
    pub fn with_config_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(dir.into());
        self
    }

    /// The networks this config serves.
    pub fn serving(&self) -> Serving {
        if self.tailscale.is_some() {
            Serving::Both
        } else if self.mode == Some(AuthMode::Lan) {
            Serving::Lan
        } else {
            Serving::Tailnet
        }
    }

    fn validate(&self) -> Result<()> {
        if self.listen.ip().is_unspecified() && !self.allow_wildcard {
            return Err(Error::new(format!(
                "listen {} is a wildcard address; bind one address, or set allow_wildcard to accept every interface",
                self.listen
            )));
        }
        if let Some(name) = &self.name {
            if name.trim().is_empty() {
                return Err(Error::new("name must not be empty"));
            }
        }
        self.runs.validate_mode()?;
        if self.hosts.iter().any(|host| host.trim().is_empty()) {
            return Err(Error::new("hosts entries must not be empty"));
        }
        if let Some(control) = &self.control {
            if control.owner.is_some() && control.socket.is_none() {
                return Err(Error::new(
                    "control.owner needs control.socket, in a directory that account can reach",
                ));
            }
            if control
                .socket
                .as_deref()
                .is_some_and(|socket| !expand_tilde(socket).is_absolute())
            {
                return Err(Error::new("control.socket must be an absolute path"));
            }
        }
        if self.power.keep_awake_after_s > MAX_KEEP_AWAKE_AFTER_S {
            return Err(Error::new(format!(
                "power.keep_awake_after_s must be 0-{MAX_KEEP_AWAKE_AFTER_S} seconds"
            )));
        }
        if let Some(seconds) = self.power.idle_suspend_after_s {
            if seconds > MAX_IDLE_SUSPEND_AFTER_S {
                return Err(Error::new(format!(
                    "power.idle_suspend_after_s must be 0-{MAX_IDLE_SUSPEND_AFTER_S} seconds"
                )));
            }
        }
        if self.runs.enabled
            && self
                .runs
                .volume
                .as_deref()
                .is_none_or(|volume| volume.trim().is_empty())
        {
            return Err(Error::new(
                "runs.volume is required when runs.enabled is true",
            ));
        }
        crate::runs::exec::validate_operator_env(&self.runs.env)?;
        self.validate_mounts(false)?;
        if let Some(image) = &self.runs.image {
            validate_image_reference("runs.image", image)?;
        }
        for (name, image) in &self.runs.images {
            let field = format!("runs.images[{name:?}]");
            barge::run::validate_image_profile(name)
                .map_err(|error| Error::new(format!("{field}: {error}")))?;
            if image.contains("://") {
                return Err(Error::new(format!(
                    "{field} {image:?} must be a local Podman image reference"
                )));
            }
            validate_image_reference(&field, image)?;
        }
        if let Some(presence) = &self.presence {
            let dir_str = presence.dir.to_string_lossy();
            if presence.dir.as_os_str().is_empty()
                || dir_str.trim().is_empty()
                || dir_str.contains('\0')
            {
                return Err(Error::new("presence.dir must be a non-empty path"));
            }
            if presence.max_age_s == 0 {
                return Err(Error::new("presence.max_age_s must be greater than zero"));
            }
        }
        match &self.tailscale {
            Some(block) => self.validate_both(block),
            None if self.mode == Some(AuthMode::Lan) => Ok(()),
            None => {
                if self.allowed_nodes.is_empty() {
                    return Err(Error::new(
                        "allowed_nodes is empty; list the tailnet nodes allowed to control this machine",
                    ));
                }
                check_nodes(&self.allowed_nodes)
            }
        }
    }

    fn validate_mounts(&self, loaded: bool) -> Result<()> {
        if self.runs.mounts.is_empty() {
            return Ok(());
        }
        let state = self.resolved_state_dir();
        let mut protected = vec![state.clone()];
        let control = self.control_socket();
        if let Some(dir) = control.parent() {
            protected.push(dir.to_path_buf());
        }
        if let Some(dir) = &self.config_dir {
            protected.push(dir.clone());
        }
        if let Some(key) = self.key_path() {
            protected.push(key);
        }
        if let Some(dir) = &self.runs.barge_state_dir {
            protected.push(dir.clone());
        }
        if loaded {
            if let Some(name) = &self.runs.volume {
                let barge = match &self.runs.barge_state_dir {
                    Some(dir) => barge::Barge::open_read_only_with(
                        dir,
                        barge::os::platform(),
                        std::sync::Arc::new(barge::SystemClock::new()),
                    ),
                    None => barge::Barge::open_read_only(),
                }
                .map_err(|e| Error::new(format!("cannot inspect runs volume: {e}")))?;
                let volume = barge
                    .volume(name)
                    .map_err(|e| Error::new(format!("cannot inspect runs volume: {e}")))?;
                protected.push(volume.base());
            }
        }
        let protected: Vec<_> = protected.iter().map(|p| resolved_path(p)).collect();
        let mut seen = std::collections::HashSet::new();
        for mount in &self.runs.mounts {
            let path = &mount.path;
            if !path.is_absolute() || path.to_string_lossy().contains(':') {
                return Err(Error::new(format!(
                    "runs.mounts path {} must be absolute and contain no colon",
                    path.display()
                )));
            }
            let canonical = fs::canonicalize(path).map_err(|e| {
                Error::new(format!(
                    "runs.mounts path {} is unavailable: {e}",
                    path.display()
                ))
            })?;
            if canonical == Path::new("/")
                || protected
                    .iter()
                    .any(|p| canonical.starts_with(p) || p.starts_with(&canonical))
            {
                return Err(Error::new(format!(
                    "runs.mounts path {} overlaps protected config, state, control socket or run volume base",
                    path.display()
                )));
            }
            if !seen.insert(canonical) {
                return Err(Error::new(format!(
                    "runs.mounts contains duplicate path {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    fn validate_both(&self, block: &TailscaleConfig) -> Result<()> {
        if self.mode == Some(AuthMode::Tailscale) {
            return Err(Error::new(
                "mode tailscale cannot be combined with a tailscale block: listen is the LAN address, so remove mode or set it to lan",
            ));
        }
        if !self.allowed_nodes.is_empty() {
            return Err(Error::new(
                "allowed_nodes cannot sit beside a tailscale block; move the list into tailscale.allowed_nodes",
            ));
        }
        if let TailnetListen::Addr(addr) = block.listen {
            if addr.ip().is_unspecified() && !self.allow_wildcard {
                return Err(Error::new(format!(
                    "tailscale.listen {addr} is a wildcard address; name the tailnet address, or set allow_wildcard"
                )));
            }
            // A paired client dials the tailnet name on the port its record
            // holds, which is the LAN port, so both listeners share it.
            if addr.port() != self.listen.port() {
                return Err(Error::new(format!(
                    "tailscale.listen {addr} must use the LAN port {}: paired clients dial one port on both networks",
                    self.listen.port()
                )));
            }
        }
        check_nodes(&block.allowed_nodes)
    }

    pub fn key_path(&self) -> Option<PathBuf> {
        self.key_file.as_deref().map(expand_tilde)
    }

    /// Where the local control socket is.
    pub fn control_socket(&self) -> PathBuf {
        match self.control.as_ref().and_then(|c| c.socket.as_deref()) {
            Some(socket) => expand_tilde(socket),
            None => self
                .resolved_state_dir()
                .join(barge_machine::CONTROL_SOCKET_NAME),
        }
    }

    /// What no run container may see.
    pub(crate) fn private_paths(&self) -> PrivatePaths {
        let mut trees = vec![self.resolved_state_dir()];
        trees.extend(self.config_dir.clone());
        let mut files = vec![self.control_socket()];
        files.extend(self.key_path());
        PrivatePaths::new(trees, files)
    }

    pub(crate) fn control_settings(&self) -> Result<ControlSettings> {
        let owner = self
            .control
            .as_ref()
            .and_then(|control| control.owner.as_deref())
            .map(user_id)
            .transpose()?;
        Ok(ControlSettings {
            socket: self.control_socket(),
            owner,
            configured: self.control.is_some(),
        })
    }

    /// The directory where `barged` persists `machine-id` and `clients.json`.
    pub fn resolved_state_dir(&self) -> PathBuf {
        if let Some(dir) = self.state_dir.as_deref() {
            return expand_tilde(dir);
        }
        if let Some(parent) = self
            .key_path()
            .and_then(|path| path.parent().map(Path::to_path_buf))
        {
            return parent;
        }
        fallback_state_dir()
    }

    /// Display name advertised in mDNS TXT records.
    pub fn display_name(&self) -> String {
        if let Some(name) = self
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return name.to_string();
        }
        os_hostname()
            .and_then(|name| {
                let short = name.split('.').next().unwrap_or_default().trim();
                (!short.is_empty()).then(|| short.to_string())
            })
            .unwrap_or_else(|| "barged".to_string())
    }

    /// The tailnet allowlist this config declares.
    pub fn allowlist(&self) -> crate::Allowlist {
        let nodes = match &self.tailscale {
            Some(block) => &block.allowed_nodes,
            None => &self.allowed_nodes,
        };
        crate::Allowlist::new(nodes.iter().cloned())
    }

    /// The socket tailscaled's local API answers on for this config.
    pub fn tailnet_socket(&self) -> PathBuf {
        self.tailscale
            .as_ref()
            .and_then(|block| block.socket.clone())
            .unwrap_or_else(|| self.tailscale_socket.clone())
    }

    /// The resolved presence directory config, when configured.
    pub fn resolved_presence(&self) -> Option<PresenceConfig> {
        self.presence.as_ref().map(|presence| PresenceConfig {
            dir: expand_tilde(&presence.dir),
            max_age_s: presence.max_age_s,
        })
    }
}

/// The state directory when `state_dir` is unset and no key file names one:
/// `BARGED_STATE_DIR`, then systemd's `STATE_DIRECTORY`, then
/// `$XDG_STATE_HOME/barged`, then `~/.local/state/barged`, then `/var/lib/barged`.
/// The presence helper reads the daemon's identity from here too.
pub fn fallback_state_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("BARGED_STATE_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("STATE_DIRECTORY").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir);
    }
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(dir).join("barged");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".local/state/barged");
    }
    PathBuf::from("/var/lib/barged")
}

impl RunsConfig {
    /// Whether operator-configured SSH-to-HTTPS rewrites apply.
    ///
    /// Explicit `git_https_rewrite` always wins. When left unset,
    /// `workstation` mode disables operator rewrites unless
    /// `git_https_rewrite_hosts` is explicitly configured; `managed` mode
    /// keeps rewrites on by default.
    pub fn effective_git_https_rewrite(&self) -> bool {
        match self.git_https_rewrite {
            Some(enabled) => enabled,
            None => {
                self.git_https_rewrite_hosts.is_some() || self.mode != Some(RunMode::Workstation)
            }
        }
    }

    /// Whether relay-enabled hosts may be rewritten to HTTPS in relay phases.
    ///
    /// Explicit `git_https_rewrite: false` disables all rewrites, including
    /// relay hosts; leaving it unset still lets a relay-enabled target rewrite
    /// its relay hosts so the HTTPS relay works out of the box.
    pub fn allows_relay_git_https_rewrite(&self) -> bool {
        self.git_https_rewrite != Some(false)
    }

    /// Effective operator host list when `effective_git_https_rewrite` is true.
    pub fn effective_git_https_rewrite_hosts(&self) -> Vec<String> {
        self.git_https_rewrite_hosts.clone().unwrap_or_else(|| {
            DEFAULT_RUN_GIT_HTTPS_REWRITE_HOSTS
                .iter()
                .map(|host| (*host).to_string())
                .collect()
        })
    }

    pub(crate) fn validate_mode(&self) -> Result<()> {
        if self.isolation == RunIsolation::Unit && !cfg!(target_os = "linux") {
            return Err(Error::new(
                "runs.isolation \"unit\" requires Linux: native runs use systemd user units there; set it to \"none\" on this host",
            ));
        }
        if self.mode == Some(RunMode::Unknown) {
            return Err(Error::new(
                "runs.mode must be \"managed\" or \"workstation\"",
            ));
        }
        if !self.enabled {
            return Ok(());
        }
        if self.max_services > 0 && self.max_service_ttl_s == 0 {
            return Err(Error::new(
                "runs.max_service_ttl_s must be positive when services are enabled",
            ));
        }
        match self.mode {
            None => Err(Error::new(
                "runs.enabled requires runs.mode; set it to \"managed\" or \"workstation\"",
            )),
            Some(RunMode::Workstation) if self.image.is_some() => Err(Error::new(
                "runs.image requires runs.mode to be \"managed\"",
            )),
            Some(RunMode::Workstation) if !self.images.is_empty() => Err(Error::new(
                "runs.images requires runs.mode to be \"managed\"",
            )),
            Some(_) => Ok(()),
        }
    }
}

fn validate_image_reference(field: &str, image: &str) -> Result<()> {
    if image.is_empty()
        || image.starts_with('-')
        || image.chars().any(|ch| ch.is_whitespace() || ch == '\0')
    {
        return Err(Error::new(format!(
            "{field} {image:?} must be a non-empty image reference without whitespace or leading '-'"
        )));
    }
    Ok(())
}

// Resolve existing ancestors too, so protection works before state files exist.
pub(crate) fn resolved_path(path: &Path) -> PathBuf {
    if let Ok(path) = fs::canonicalize(path) {
        return path;
    }
    match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => resolved_path(parent).join(name),
        _ => path.to_path_buf(),
    }
}

fn check_nodes(nodes: &[String]) -> Result<()> {
    for node in nodes {
        if node.trim().is_empty() {
            return Err(Error::new("allowed_nodes contains an empty entry"));
        }
    }
    Ok(())
}

fn expand_tilde(path: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        std::env::var_os("HOME")
            .map_or_else(|| path.to_path_buf(), |home| PathBuf::from(home).join(rest))
    } else {
        path.to_path_buf()
    }
}

/// The user id of a configured account.
fn user_id(name: &str) -> Result<u32> {
    let unknown = || {
        Error::new(format!(
            "control.owner {name:?} is not a user on this machine"
        ))
    };
    let account = CString::new(name).map_err(|_| unknown())?;
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buffer = vec![0 as libc::c_char; 16 * 1024];
    let mut found: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: `account` is NUL-terminated, and `entry`, `buffer` (of the length
    // passed) and `found` are live and writable for the call.
    let status = unsafe {
        libc::getpwnam_r(
            account.as_ptr(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() {
        return Err(unknown());
    }
    // SAFETY: a non-null result means `getpwnam_r` filled `entry`.
    Ok(unsafe { entry.assume_init() }.pw_uid)
}

/// This machine's host name as the OS reports it.
pub(crate) fn os_hostname() -> Option<String> {
    let mut buf = [0 as libc::c_char; 256];
    // SAFETY: `buf` is a live, writable buffer of `buf.len()` bytes.
    if unsafe { libc::gethostname(buf.as_mut_ptr(), buf.len()) } != 0 {
        return None;
    }
    buf[buf.len() - 1] = 0;
    // SAFETY: `buf` is NUL-terminated above.
    let name = unsafe { CStr::from_ptr(buf.as_ptr()) }
        .to_string_lossy()
        .trim()
        .to_string();
    (!name.is_empty()).then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    fn document(listen: &str, nodes: &str) -> Vec<u8> {
        format!(r#"{{"listen":"{listen}","allowed_nodes":{nodes}}}"#).into_bytes()
    }

    #[test]
    fn a_control_owner_needs_a_socket_it_can_reach_and_runs_never_see_it() {
        let parse = |control: &str| {
            Config::parse(
                format!(r#"{{"listen":"127.0.0.1:0","mode":"lan","control":{control}}}"#)
                    .as_bytes(),
            )
        };
        assert!(parse(r#"{"owner":"root"}"#).is_err());
        assert!(parse(r#"{"socket":"relative.sock"}"#).is_err());
        let unknown = parse(r#"{"owner":"no-such-barge-user","socket":"/run/c/c.sock"}"#)
            .unwrap()
            .control_settings()
            .unwrap_err();
        assert!(unknown.message().contains("not a user"), "{unknown}");
        let owned = parse(r#"{"owner":"root","socket":"/run/c/c.sock"}"#)
            .unwrap()
            .control_settings()
            .unwrap();
        assert_eq!(owned.owner, Some(0));
        assert!(owned.configured);

        let temp = barge::testing::TempDir::new("barged-control-mount").unwrap();
        let dir = temp.folder("control").unwrap();
        let mounted = Config::parse(
            format!(
                r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{},"control":{{"socket":{}}},"runs":{{"mounts":[{{"path":{}}}]}}}}"#,
                serde_json::to_string(&temp.child("state")).unwrap(),
                serde_json::to_string(&dir.join("c.sock")).unwrap(),
                serde_json::to_string(&dir).unwrap(),
            )
            .as_bytes(),
        )
        .unwrap_err();
        assert!(mounted.message().contains("overlaps"), "{mounted}");
    }

    #[test]
    fn a_valid_config_carries_its_allowlist_and_default_socket() {
        let config = Config::parse(&document("100.64.0.2:9777", r#"["macbook"]"#)).unwrap();
        assert_eq!(
            config.listen,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 2)), 9777)
        );
        assert_eq!(config.serving(), Serving::Tailnet);
        assert_eq!(config.allowed_nodes, vec!["macbook".to_string()]);
        assert_eq!(
            config.tailscale_socket,
            PathBuf::from(DEFAULT_TAILSCALE_SOCKET)
        );
        assert_eq!(
            config.tailnet_socket(),
            PathBuf::from(DEFAULT_TAILSCALE_SOCKET)
        );
        assert!(config
            .allowlist()
            .accepts(&crate::PeerNode::new("n1", "macbook")));
    }

    #[test]
    fn lan_config_needs_no_key_file_and_wildcard_requires_explicit_opt_in() {
        let minimal_lan = br#"{"listen":"192.0.2.20:9777","mode":"lan"}"#;
        assert_eq!(Config::parse(minimal_lan).unwrap().serving(), Serving::Lan);

        let denied = br#"{"listen":"0.0.0.0:9777","mode":"lan","key_file":"/test/key"}"#;
        let allowed =
            br#"{"listen":"0.0.0.0:9777","mode":"lan","key_file":"/test/key","allow_wildcard":true}"#;
        assert!(Config::parse(denied).is_err());
        assert_eq!(Config::parse(allowed).unwrap().serving(), Serving::Lan);
    }

    #[test]
    fn the_combined_shape_serves_both_networks_and_may_have_an_empty_tailnet_list() {
        let combined = br#"{
            "listen": "192.0.2.20:9777",
            "mode": "lan",
            "tailscale": {"listen": "auto"}
        }"#;
        let config = Config::parse(combined).unwrap();
        assert_eq!(config.serving(), Serving::Both);
        assert!(config.allowlist().entries().is_empty());
        let block = config.tailscale.as_ref().unwrap();
        assert_eq!(block.listen, TailnetListen::Auto);

        // The mode may be omitted: a tailscale block names the LAN half.
        let omitted = br#"{"listen":"192.0.2.20:9777","tailscale":{"listen":"auto"}}"#;
        assert_eq!(Config::parse(omitted).unwrap().serving(), Serving::Both);

        let fixed = br#"{
            "listen": "192.0.2.20:9777",
            "mode": "lan",
            "tailscale": {"listen": "100.64.0.9:9777", "allowed_nodes": ["macbook"], "socket": "/run/ts.sock"}
        }"#;
        let config = Config::parse(fixed).unwrap();
        assert_eq!(
            config.tailscale.as_ref().unwrap().listen,
            TailnetListen::Addr(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(100, 64, 0, 9)),
                9777
            ))
        );
        assert!(config
            .allowlist()
            .accepts(&crate::PeerNode::new("n2", "macbook")));
        assert_eq!(config.tailnet_socket(), PathBuf::from("/run/ts.sock"));
    }

    #[test]
    fn a_combined_config_refuses_the_tailnet_mode_and_a_top_level_allowlist() {
        let tailnet_mode =
            br#"{"listen":"192.0.2.20:9777","mode":"tailscale","tailscale":{"listen":"auto"}}"#;
        assert!(Config::parse(tailnet_mode).is_err());

        let stray_list = br#"{"listen":"192.0.2.20:9777","mode":"lan","allowed_nodes":["mac"],"tailscale":{"listen":"auto"}}"#;
        assert!(Config::parse(stray_list).is_err());

        let bad_listen = br#"{"listen":"192.0.2.20:9777","tailscale":{"listen":"yesterday"}}"#;
        assert!(Config::parse(bad_listen).is_err());

        let wildcard = br#"{"listen":"192.0.2.20:9777","tailscale":{"listen":"0.0.0.0:9777"}}"#;
        assert!(Config::parse(wildcard).is_err());

        let other_port =
            br#"{"listen":"192.0.2.20:9777","tailscale":{"listen":"100.64.0.9:4000"}}"#;
        assert!(Config::parse(other_port).is_err());
    }

    #[test]
    fn the_shipped_example_is_valid_json_this_parser_accepts() {
        // The guide says `cp packaging/barged/config.example.json …` and edit
        // the values, so the shipped file has to be a document `Config::parse`
        // takes as-is: JSON has no comments.
        let example = include_bytes!("../../../packaging/barged/config.example.json");
        let config = Config::parse(example).expect("the shipped example config parses");
        assert_eq!(config.allowed_nodes.len(), 1);
        assert!(!config.listen.ip().is_unspecified());
        assert_eq!(
            config.tailscale_socket,
            PathBuf::from(DEFAULT_TAILSCALE_SOCKET)
        );
    }

    #[test]
    fn enabled_runs_require_an_explicit_mode() {
        let mut doc = serde_json::json!({
            "listen": "127.0.0.1:9777",
            "mode": "lan",
            "runs": {"enabled": true, "volume": "Builds"}
        });
        let error = Config::parse(&serde_json::to_vec(&doc).unwrap()).unwrap_err();
        assert!(error
            .message()
            .contains("set it to \"managed\" or \"workstation\""));
        doc["runs"]["mode"] = serde_json::json!("future_mode");
        assert!(Config::parse(&serde_json::to_vec(&doc).unwrap()).is_err());
        doc["runs"]["mode"] = serde_json::json!("workstation");
        assert_eq!(
            Config::parse(&serde_json::to_vec(&doc).unwrap())
                .unwrap()
                .runs
                .mode,
            Some(RunMode::Workstation)
        );
        doc["runs"]["image"] = serde_json::json!("localhost/run:test");
        assert!(Config::parse(&serde_json::to_vec(&doc).unwrap()).is_err());
    }

    #[test]
    fn runs_is_disabled_by_default_and_requires_a_volume_when_enabled() {
        let minimal_lan = br#"{"listen":"192.0.2.20:9777","mode":"lan"}"#;
        let config = Config::parse(minimal_lan).unwrap();
        assert_eq!(config.power.keep_awake_after_s, DEFAULT_KEEP_AWAKE_AFTER_S);
        assert!(!config.runs.enabled);
        assert!(config.runs.images.is_empty());
        assert_eq!(config.runs.log_retention_s, DEFAULT_RUN_LOG_RETENTION_S);
        assert_eq!(config.runs.outputs_max_bytes, DEFAULT_RUN_OUTPUTS_MAX_BYTES);
        assert_eq!(config.runs.max_seed_bytes, DEFAULT_RUN_MAX_SEED_BYTES);
        assert_eq!(
            config.runs.max_submodule_bytes,
            DEFAULT_RUN_MAX_SUBMODULE_BYTES
        );
        assert_eq!(config.runs.git_https_rewrite, None);
        assert!(config.runs.effective_git_https_rewrite());
        assert!(config.runs.allows_relay_git_https_rewrite());
        assert_eq!(
            config.runs.effective_git_https_rewrite_hosts(),
            ["github.com"]
        );

        let missing_volume =
            br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"managed"}}"#;
        assert!(Config::parse(missing_volume).is_err());

        let enabled = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"managed","volume":"Builds","log_retention_s":3600,"image":"localhost/barge-run:fedora45"}}"#;
        let config = Config::parse(enabled).unwrap();
        assert!(config.runs.enabled);
        assert_eq!(config.runs.volume.as_deref(), Some("Builds"));
        assert_eq!(config.runs.log_retention_s, 3600);
        assert_eq!(
            config.runs.image.as_deref(),
            Some("localhost/barge-run:fedora45")
        );

        for bad_image in ["", "   ", "-flag", "localhost/barge run:1", "img\0x"] {
            let doc = serde_json::json!({
                "listen": "192.0.2.20:9777",
                "mode": "lan",
                "runs": {"enabled": true, "mode": "managed", "volume": "Builds", "image": bad_image}
            });
            assert!(
                Config::parse(&serde_json::to_vec(&doc).unwrap()).is_err(),
                "expected invalid runs.image {bad_image:?} to be rejected"
            );
        }
    }

    #[test]
    fn runs_isolation_defaults_by_platform_and_mode_and_accepts_explicit_opt_out() {
        assert_eq!(
            RunsConfig::default().isolation,
            default_run_isolation_for_platform(cfg!(target_os = "linux"))
        );
        assert_eq!(
            RunIsolation::default(),
            default_run_isolation_for_platform(cfg!(target_os = "linux"))
        );
        assert_eq!(default_run_isolation_for_platform(true), RunIsolation::Unit);
        assert_eq!(
            default_run_isolation_for_platform(false),
            RunIsolation::None
        );

        for mode in ["managed", "workstation"] {
            let base = serde_json::json!({
                "listen": "192.0.2.20:9777",
                "mode": "lan",
                "runs": {"enabled": true, "mode": mode, "volume": "Builds"}
            });
            let config = Config::parse(&serde_json::to_vec(&base).unwrap()).unwrap();
            assert_eq!(
                config.runs.isolation,
                default_run_isolation_for_platform(cfg!(target_os = "linux")),
                "unset isolation for {mode} mode"
            );

            let mut opt_out = base;
            opt_out["runs"]["isolation"] = serde_json::json!("none");
            assert_eq!(
                Config::parse(&serde_json::to_vec(&opt_out).unwrap())
                    .unwrap()
                    .runs
                    .isolation,
                RunIsolation::None,
                "explicit none opt-out for {mode} mode"
            );
        }

        let unit = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"managed","volume":"Builds","isolation":"unit"}}"#;
        let parsed = Config::parse(unit);
        if cfg!(target_os = "linux") {
            assert_eq!(parsed.unwrap().runs.isolation, RunIsolation::Unit);
        } else {
            let error = parsed.expect_err("unit isolation is Linux only");
            assert!(error.message().contains("requires Linux"), "{error:?}");
        }

        let unknown =
            br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"isolation":"sandbox"}}"#;
        assert!(Config::parse(unknown).is_err());
    }

    #[test]
    fn named_run_images_require_valid_names_references_and_managed_mode() {
        let mut doc = serde_json::json!({
            "listen": "192.0.2.20:9777",
            "mode": "lan",
            "runs": {
                "enabled": true,
                "mode": "managed",
                "volume": "Builds",
                "images": {"custom": "localhost/barge-run:test"}
            }
        });
        let config = Config::parse(doc.to_string().as_bytes()).unwrap();
        assert_eq!(config.runs.images["custom"], "localhost/barge-run:test");
        assert!(config.runs.image.is_none());

        for (name, image) in [
            ("", "localhost/run:test"),
            ("../bad", "localhost/run:test"),
            ("Upper", "localhost/run:test"),
            ("custom", ""),
            ("custom", "-flag"),
            ("custom", "localhost/bad image:test"),
            ("custom", "docker://registry.example/run:test"),
        ] {
            let mut invalid = doc.clone();
            invalid["runs"]["images"] = serde_json::json!({(name): image});
            let error = Config::parse(invalid.to_string().as_bytes()).unwrap_err();
            assert!(
                error.message().contains(&format!("runs.images[{name:?}]")),
                "{error}"
            );
        }
        doc["runs"]["mode"] = serde_json::json!("workstation");
        let error = Config::parse(doc.to_string().as_bytes()).unwrap_err();
        assert!(error.message().contains("runs.images requires runs.mode"));
    }

    #[test]
    fn post_run_awake_linger_accepts_zero_and_caps_at_one_hour() {
        for (seconds, accepted) in [(0, true), (3_600, true), (3_601, false)] {
            let document = serde_json::json!({
                "listen": "192.0.2.20:9777",
                "mode": "lan",
                "power": {"keep_awake_after_s": seconds}
            });
            let result = Config::parse(&serde_json::to_vec(&document).unwrap());
            assert_eq!(result.is_ok(), accepted, "keep_awake_after_s={seconds}");
            if let Ok(config) = result {
                assert_eq!(config.power.keep_awake_after_s, seconds);
            }
        }
    }

    #[test]
    fn idle_suspend_after_defaults_to_fifteen_minutes_and_caps_at_a_day() {
        let minimal = br#"{"listen":"192.0.2.20:9777","mode":"lan"}"#;
        assert_eq!(
            Config::parse(minimal).unwrap().power.idle_suspend_after_s(),
            DEFAULT_IDLE_SUSPEND_AFTER_S
        );

        for (seconds, accepted) in [(0, true), (900, true), (86_400, true), (86_401, false)] {
            let document = serde_json::json!({
                "listen": "192.0.2.20:9777",
                "mode": "lan",
                "power": {"idle_suspend_after_s": seconds}
            });
            let result = Config::parse(&serde_json::to_vec(&document).unwrap());
            assert_eq!(result.is_ok(), accepted, "idle_suspend_after_s={seconds}");
            if let Ok(config) = result {
                assert_eq!(config.power.idle_suspend_after_s, Some(seconds));
                assert_eq!(config.power.idle_suspend_after_s(), seconds);
            }
        }
    }

    #[test]
    fn runs_env_accepts_an_operator_path_and_refuses_managed_names() {
        let mut doc = serde_json::json!({
            "listen": "192.0.2.20:9777",
            "mode": "lan",
            "runs": {"env": {"PATH": "/opt/tools:/usr/bin", "LANG": "C"}}
        });
        let config = Config::parse(&serde_json::to_vec(&doc).unwrap()).unwrap();
        assert_eq!(config.runs.env["PATH"], "/opt/tools:/usr/bin");
        assert_eq!(config.runs.env["LANG"], "C");

        for name in [
            "BARGE_WORK_DIR",
            "BARGE_SCRATCH_DIR",
            "BARGE_CACHE_DIR",
            "BARGE_SHARED_CACHE_DIR",
            "TMPDIR",
            "TMP",
            "TEMP",
            "HOME",
            "USER",
            "CARGO_TARGET_DIR",
            "BAD=KEY",
        ] {
            doc["runs"]["env"] = serde_json::json!({name: "override"});
            let error = Config::parse(&serde_json::to_vec(&doc).unwrap()).unwrap_err();
            assert!(error.message().contains("runs.env"));
            assert!(error.message().contains(name));
        }
    }

    #[test]
    fn git_https_rewrite_can_be_disabled_and_hosts_configured() {
        let bytes = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"git_https_rewrite":false,"git_https_rewrite_hosts":["github.example.com"]}}"#;
        let config = Config::parse(bytes).unwrap();
        assert_eq!(config.runs.git_https_rewrite, Some(false));
        assert!(!config.runs.effective_git_https_rewrite());
        assert!(!config.runs.allows_relay_git_https_rewrite());
        assert_eq!(
            config.runs.effective_git_https_rewrite_hosts(),
            ["github.example.com"]
        );
    }

    #[test]
    fn git_https_rewrite_defaults_by_run_mode_and_supports_explicit_opt_in() {
        let managed = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"managed","volume":"Builds"}}"#;
        let managed_cfg = Config::parse(managed).unwrap();
        assert!(managed_cfg.runs.effective_git_https_rewrite());
        assert!(managed_cfg.runs.allows_relay_git_https_rewrite());
        assert_eq!(
            managed_cfg.runs.effective_git_https_rewrite_hosts(),
            ["github.com"]
        );

        let workstation_default = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"workstation","volume":"Builds"}}"#;
        let ws_default = Config::parse(workstation_default).unwrap();
        assert_eq!(ws_default.runs.git_https_rewrite, None);
        assert!(!ws_default.runs.effective_git_https_rewrite());
        assert!(ws_default.runs.allows_relay_git_https_rewrite());

        let workstation_opt_in = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"workstation","volume":"Builds","git_https_rewrite":true}}"#;
        let ws_opt_in = Config::parse(workstation_opt_in).unwrap();
        assert!(ws_opt_in.runs.effective_git_https_rewrite());
        assert_eq!(
            ws_opt_in.runs.effective_git_https_rewrite_hosts(),
            ["github.com"]
        );

        let workstation_hosts = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"workstation","volume":"Builds","git_https_rewrite_hosts":["git.corp.example"]}}"#;
        let ws_hosts = Config::parse(workstation_hosts).unwrap();
        assert!(ws_hosts.runs.effective_git_https_rewrite());
        assert_eq!(
            ws_hosts.runs.effective_git_https_rewrite_hosts(),
            ["git.corp.example"]
        );

        let workstation_explicit_off = br#"{"listen":"192.0.2.20:9777","mode":"lan","runs":{"enabled":true,"mode":"workstation","volume":"Builds","git_https_rewrite":false}}"#;
        let ws_off = Config::parse(workstation_explicit_off).unwrap();
        assert!(!ws_off.runs.effective_git_https_rewrite());
        assert!(!ws_off.runs.allows_relay_git_https_rewrite());
    }

    #[test]
    fn removed_git_credentials_config_is_rejected() {
        let bytes = br#"{
            "listen": "192.0.2.20:9777",
            "mode": "lan",
            "runs": {
                "enabled": true,
                "mode": "managed",
                "volume": "Builds",
                "git_credentials": {
                    "token_file": "/etc/barged/git-token",
                    "repositories": ["inflatable-cookie/praxis"]
                }
            }
        }"#;
        assert!(Config::parse(bytes).is_err());
    }

    #[test]
    fn operator_mounts_validate_paths_and_protected_ancestors() {
        let temp = barge::testing::TempDir::new("barged-mounts").unwrap();
        let tools = temp.child("tools");
        let state = temp.child("state");
        let config_dir = temp.child("config");
        fs::create_dir_all(&tools).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(state.join("sealing.key"), "key").unwrap();
        let config_path = config_dir.join("config.json");
        let mut doc = serde_json::json!({"listen":"127.0.0.1:0", "mode":"lan", "state_dir":state, "runs":{"mounts":[{"path":tools}]}});
        let load = |doc: &serde_json::Value| {
            fs::write(&config_path, serde_json::to_vec(doc).unwrap()).unwrap();
            Config::load(&config_path)
        };
        assert!(!load(&doc).unwrap().runs.mounts[0].writable);
        for path in [
            PathBuf::from("/"),
            PathBuf::from("relative"),
            temp.child("missing"),
            state.clone(),
            state.join("sealing.key"),
            config_dir.clone(),
            temp.path().to_path_buf(),
        ] {
            doc["runs"]["mounts"] = serde_json::json!([{"path":path}]);
            assert!(load(&doc).is_err(), "accepted {}", path.display());
        }
        doc["runs"]["mounts"] =
            serde_json::json!([{"path":tools}, {"path":tools, "writable":true}]);
        assert!(load(&doc).unwrap_err().message().contains("duplicate"));
        #[cfg(unix)]
        {
            let alias = temp.child("alias");
            std::os::unix::fs::symlink(&state, &alias).unwrap();
            doc["runs"]["mounts"] = serde_json::json!([{"path":alias}]);
            assert!(load(&doc).is_err());
        }
    }

    #[test]
    fn operator_mounts_protect_run_volume_base() {
        use barge::FakeOs;
        use std::sync::Arc;
        let temp = barge::testing::TempDir::new("barged-mount-volume").unwrap();
        let volume = temp.child("volume");
        let root_dir = "betterthanclay/.local/share/barge-runs";
        let base = volume.join(root_dir);
        let sibling = volume.join("betterthanclay/.cargo/bin");
        let inside = base.join("areas");
        let account = temp.child("barge-state");
        let config = temp.child("config");
        fs::create_dir_all(&base).unwrap();
        fs::create_dir_all(&sibling).unwrap();
        fs::create_dir_all(&inside).unwrap();
        fs::create_dir_all(&config).unwrap();
        let os = Arc::new(FakeOs::with_volume(
            &volume,
            "11111111-2222-3333-4444-555555555555",
            50 << 30,
        ));
        let barge =
            barge::Barge::open_with(&account, os, Arc::new(barge::SystemClock::new())).unwrap();
        barge
            .register_volume(barge::VolumeRegistration::new("Builds", &volume).root_dir(root_dir))
            .unwrap();
        let mut doc = serde_json::json!({
            "listen": "127.0.0.1:0",
            "mode": "lan",
            "state_dir": temp.child("daemon"),
            "runs": {
                "volume": "Builds",
                "barge_state_dir": account,
                "mounts": [{"path": sibling}]
            }
        });
        let path = config.join("config.json");
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
        assert!(
            Config::load(&path).is_ok(),
            "rejected sibling under volume mount"
        );

        for protected_path in [base, inside, volume] {
            doc["runs"]["mounts"] = serde_json::json!([{"path":protected_path}]);
            fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();
            assert!(Config::load(&path)
                .unwrap_err()
                .message()
                .contains("protected"));
        }
    }

    #[test]
    fn config_load_records_config_directory() {
        let temp = barge::testing::TempDir::new("barged-config-dir").unwrap();
        let path = temp.child("config.json");
        fs::write(&path, br#"{"listen":"192.0.2.20:9777","mode":"lan"}"#).unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.config_dir(), Some(temp.path()));
    }

    #[test]
    fn the_packaged_example_config_parses() {
        let example = include_bytes!("../../../packaging/barged/config.example.json");
        Config::parse(example).expect("the example config must stay valid");
    }

    #[test]
    fn a_wildcard_bind_an_empty_allowlist_and_stray_fields_are_refused() {
        for bytes in [
            document("0.0.0.0:9777", r#"["macbook"]"#),
            document("[::]:9777", r#"["macbook"]"#),
            document("100.64.0.2:9777", "[]"),
            document("100.64.0.2:9777", r#"[""]"#),
            br#"{"listen":"100.64.0.2:9777","allowed_nodes":["macbook"],"extra":1}"#.to_vec(),
            b"not json".to_vec(),
        ] {
            assert!(
                Config::parse(&bytes).is_err(),
                "{}",
                String::from_utf8_lossy(&bytes)
            );
        }
    }

    #[test]
    fn presence_config_parses_defaults_and_validates_fields() {
        let minimal = br#"{"listen":"192.0.2.20:9777","mode":"lan","presence":{"dir":"/run/barge-presence"}}"#;
        let config = Config::parse(minimal).unwrap();
        let presence = config.presence.unwrap();
        assert_eq!(presence.dir, PathBuf::from("/run/barge-presence"));
        assert_eq!(presence.max_age_s, DEFAULT_PRESENCE_MAX_AGE_S);

        let custom = br#"{"listen":"192.0.2.20:9777","mode":"lan","presence":{"dir":"/run/barge-presence","max_age_s":900}}"#;
        let config = Config::parse(custom).unwrap();
        assert_eq!(config.presence.unwrap().max_age_s, 900);

        for invalid in [
            br#"{"listen":"192.0.2.20:9777","mode":"lan","presence":{"dir":""}}"#.as_slice(),
            br#"{"listen":"192.0.2.20:9777","mode":"lan","presence":{"dir":"   "}}"#.as_slice(),
            br#"{"listen":"192.0.2.20:9777","mode":"lan","presence":{"dir":"/run/barge-presence","max_age_s":0}}"#.as_slice(),
            br#"{"listen":"192.0.2.20:9777","mode":"lan","presence":{"dir":"/run/barge-presence","extra":1}}"#.as_slice(),
        ] {
            assert!(
                Config::parse(invalid).is_err(),
                "{}",
                String::from_utf8_lossy(invalid)
            );
        }
    }
}
