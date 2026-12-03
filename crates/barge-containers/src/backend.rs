//! Container engine identifiers, capability descriptors, Docker target
//! resolution, and engine-absence detection.

use std::ffi::OsString;
use std::fmt;

/// Stable wire identifier for a container runtime backend.
///
/// Serializes transparently as its string name so consumer records keep a
/// stable wire representation across upgrades.
#[derive(
    Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(transparent)]
pub struct BackendId(String);

impl BackendId {
    /// Wrap an explicit backend identifier string.
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The `podman` engine identifier.
    #[must_use]
    pub fn podman() -> Self {
        Self::new("podman")
    }

    /// The `docker` engine identifier.
    #[must_use]
    pub fn docker() -> Self {
        Self::new("docker")
    }

    /// The `docker-compose` backend identifier.
    #[must_use]
    pub fn docker_compose() -> Self {
        Self::new("docker-compose")
    }

    /// The direct `nerdctl` engine identifier.
    #[must_use]
    pub fn nerdctl() -> Self {
        Self::new("nerdctl")
    }

    /// The Colima-backed `colima-nerdctl` backend identifier.
    #[must_use]
    pub fn colima_nerdctl() -> Self {
        Self::new("colima-nerdctl")
    }

    /// The underlying identifier text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Map a known backend identifier to its [`EngineKind`].
    #[must_use]
    pub fn engine_kind(&self) -> Option<EngineKind> {
        match self.0.as_str() {
            "podman" => Some(EngineKind::Podman),
            "docker" | "docker-compose" => Some(EngineKind::Docker),
            "nerdctl" => Some(EngineKind::Nerdctl),
            "colima-nerdctl" => Some(EngineKind::ColimaNerdctl),
            _ => None,
        }
    }
}

impl fmt::Display for BackendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Built-in container engine families supported by `barge-containers`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EngineKind {
    /// Local or systemd-wrapped Podman.
    Podman,
    /// Docker CLI talking to a Docker daemon (local, context, or host endpoint).
    Docker,
    /// Direct `nerdctl` talking to a local containerd socket.
    Nerdctl,
    /// Colima-backed `colima nerdctl --profile <name> -- ...`.
    ColimaNerdctl,
}

impl EngineKind {
    /// Static capability descriptor for this engine family.
    #[must_use]
    pub const fn capabilities(self) -> EngineCapabilities {
        match self {
            Self::Podman => EngineCapabilities {
                can_attach: true,
                can_repair_runtime: false,
                can_copy: true,
                can_stream_logs: true,
                supports_env_file_stdin: true,
                supports_pull_never: true,
                supports_container_timeout: true,
                supports_selinux_label_disable: true,
                supports_userns_keep_id: true,
            },
            Self::Docker => EngineCapabilities {
                can_attach: true,
                can_repair_runtime: false,
                can_copy: true,
                can_stream_logs: true,
                supports_env_file_stdin: true,
                supports_pull_never: true,
                supports_container_timeout: false,
                supports_selinux_label_disable: true,
                supports_userns_keep_id: false,
            },
            Self::Nerdctl => EngineCapabilities {
                can_attach: true,
                can_repair_runtime: false,
                can_copy: true,
                can_stream_logs: true,
                supports_env_file_stdin: true,
                supports_pull_never: true,
                supports_container_timeout: false,
                supports_selinux_label_disable: true,
                supports_userns_keep_id: false,
            },
            Self::ColimaNerdctl => EngineCapabilities {
                can_attach: true,
                can_repair_runtime: true,
                can_copy: true,
                can_stream_logs: true,
                supports_env_file_stdin: true,
                supports_pull_never: true,
                supports_container_timeout: false,
                supports_selinux_label_disable: true,
                supports_userns_keep_id: false,
            },
        }
    }

    /// Canonical [`BackendId`] for this engine family.
    #[must_use]
    pub fn backend_id(self) -> BackendId {
        match self {
            Self::Podman => BackendId::podman(),
            Self::Docker => BackendId::docker(),
            Self::Nerdctl => BackendId::nerdctl(),
            Self::ColimaNerdctl => BackendId::colima_nerdctl(),
        }
    }
}

/// Capabilities exposed by a container engine adapter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct EngineCapabilities {
    /// Engine supports attached container execution.
    pub can_attach: bool,
    /// Engine supports managed VM/runtime repair (Colima).
    pub can_repair_runtime: bool,
    /// Engine supports file copy into/out of containers.
    pub can_copy: bool,
    /// Engine supports streaming container logs.
    pub can_stream_logs: bool,
    /// Engine accepts `--env-file /dev/stdin` for private workload env delivery.
    pub supports_env_file_stdin: bool,
    /// Engine accepts `--pull=never` to forbid registry pulls.
    pub supports_pull_never: bool,
    /// Engine accepts an explicit container-side `--timeout=<secs>` flag on `run`.
    pub supports_container_timeout: bool,
    /// Engine accepts `--security-opt=label=disable`.
    pub supports_selinux_label_disable: bool,
    /// Engine accepts `--userns=keep-id`.
    pub supports_userns_keep_id: bool,
}

/// A Docker CLI target: either a named Docker context (`--context`) or an
/// explicit daemon endpoint (`--host`).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DockerTarget {
    /// Named Docker CLI context (`--context <name>`).
    Context(String),
    /// Explicit Docker daemon host URI or Unix socket path (`--host <endpoint>`).
    Host(String),
}

impl DockerTarget {
    /// Classify a target string as a daemon endpoint when it contains `://` or
    /// starts with `/`, otherwise as a named Docker context.
    #[must_use]
    pub fn parse(target: &str) -> Self {
        if target.contains("://") || target.starts_with('/') {
            Self::Host(target.to_owned())
        } else {
            Self::Context(target.to_owned())
        }
    }

    /// Global CLI flag pair (`--context <name>` or `--host <endpoint>`) placed
    /// before the Docker subcommand.
    #[must_use]
    pub fn cli_args(&self) -> [&str; 2] {
        match self {
            Self::Context(value) => ["--context", value.as_str()],
            Self::Host(value) => ["--host", value.as_str()],
        }
    }

    /// Environment overrides equivalent to this target.
    ///
    /// A configured `DOCKER_CONTEXT` overrides `DOCKER_HOST`, so pinning a
    /// [`DockerTarget::Host`] clears `DOCKER_CONTEXT`.
    #[must_use]
    pub fn environment(&self) -> Vec<(OsString, OsString)> {
        match self {
            Self::Context(value) => vec![(OsString::from("DOCKER_CONTEXT"), OsString::from(value))],
            Self::Host(value) => vec![
                (OsString::from("DOCKER_CONTEXT"), OsString::new()),
                (OsString::from("DOCKER_HOST"), OsString::from(value)),
            ],
        }
    }
}

/// The runtime engine's own answer that it is not running.
///
/// Decodes engine failure output once so callers keep a typed answer rather
/// than re-matching engine error text.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EngineAbsence {
    /// Colima's daemon is not running, carrying the profile name when stated.
    Colima {
        /// Profile name reported by Colima, or `None` for the default profile.
        profile: Option<String>,
    },
    /// The Docker daemon could not be reached.
    DockerDaemon,
}

impl EngineAbsence {
    /// Decode one completed command's output when the engine reported that it
    /// is not running. Reads both `stdout` and `stderr` because `docker` prints
    /// daemon refusals on either stream depending on version.
    #[must_use]
    pub fn observed_in(stdout: &str, stderr: &str) -> Option<Self> {
        if let Some(profile) = colima_absence(stderr) {
            return Some(Self::Colima { profile });
        }
        let answered = |text: &str| {
            text.contains("Cannot connect to the Docker daemon")
                || text.contains("daemon is not running")
        };
        (answered(stderr) || answered(stdout)).then_some(Self::DockerDaemon)
    }
}

fn colima_absence(stderr: &str) -> Option<Option<String>> {
    const DEFAULT: &str = "level=fatal msg=\"colima is not running\"";
    if stderr.contains(DEFAULT) {
        return Some(None);
    }
    const PREFIX: &str = "level=fatal msg=\"colima [profile=";
    let start = stderr.find(PREFIX)? + PREFIX.len();
    let rest = &stderr[start..];
    let end = rest.find("] is not running\"")?;
    Some(Some(rest[..end].to_owned()))
}

impl fmt::Display for EngineAbsence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Colima {
                profile: Some(profile),
            } => write!(f, "Colima profile `{profile}`"),
            Self::Colima { profile: None } => f.write_str("Colima"),
            Self::DockerDaemon => f.write_str("the Docker daemon"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backend_id_maps_known_engines_and_round_trips_json() {
        assert_eq!(BackendId::podman().engine_kind(), Some(EngineKind::Podman));
        assert_eq!(BackendId::docker().engine_kind(), Some(EngineKind::Docker));
        assert_eq!(
            BackendId::docker_compose().engine_kind(),
            Some(EngineKind::Docker)
        );
        assert_eq!(
            BackendId::nerdctl().engine_kind(),
            Some(EngineKind::Nerdctl)
        );
        assert_eq!(
            BackendId::colima_nerdctl().engine_kind(),
            Some(EngineKind::ColimaNerdctl)
        );
        assert_eq!(BackendId::new("custom").engine_kind(), None);

        let id = BackendId::colima_nerdctl();
        let encoded = serde_json::to_string(&id).unwrap();
        assert_eq!(encoded, "\"colima-nerdctl\"");
        let decoded: BackendId = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, id);
    }

    #[test]
    fn engine_capabilities_reflect_each_engine() {
        assert!(EngineKind::Podman.capabilities().supports_userns_keep_id);
        assert!(EngineKind::Podman.capabilities().supports_container_timeout);
        assert!(!EngineKind::Docker.capabilities().supports_userns_keep_id);
        assert!(EngineKind::ColimaNerdctl.capabilities().can_repair_runtime);
        assert!(!EngineKind::Nerdctl.capabilities().can_repair_runtime);
    }

    #[test]
    fn docker_target_distinguishes_context_and_host_endpoints() {
        assert_eq!(
            DockerTarget::parse("desktop-linux"),
            DockerTarget::Context("desktop-linux".into())
        );
        assert_eq!(
            DockerTarget::parse("unix:///var/run/docker.sock"),
            DockerTarget::Host("unix:///var/run/docker.sock".into())
        );
        assert_eq!(
            DockerTarget::parse("/var/run/docker.sock"),
            DockerTarget::Host("/var/run/docker.sock".into())
        );
        let host = DockerTarget::Host("unix:///tmp/docker.sock".into());
        assert_eq!(host.cli_args(), ["--host", "unix:///tmp/docker.sock"]);
        assert_eq!(
            host.environment(),
            vec![
                (OsString::from("DOCKER_CONTEXT"), OsString::new()),
                (
                    OsString::from("DOCKER_HOST"),
                    OsString::from("unix:///tmp/docker.sock")
                ),
            ]
        );
    }

    #[test]
    fn engine_absence_decodes_colima_and_docker_refusals() {
        assert_eq!(
            EngineAbsence::observed_in(
                "",
                "time=\"2026-04-20T08:31:53+01:00\" level=fatal msg=\"colima is not running\""
            ),
            Some(EngineAbsence::Colima { profile: None })
        );
        assert_eq!(
            EngineAbsence::observed_in(
                "",
                "level=fatal msg=\"colima [profile=work] is not running\""
            ),
            Some(EngineAbsence::Colima {
                profile: Some("work".into())
            })
        );
        assert_eq!(
            EngineAbsence::observed_in(
                "",
                "Cannot connect to the Docker daemon at unix:///var/run/docker.sock."
            ),
            Some(EngineAbsence::DockerDaemon)
        );
        assert_eq!(
            EngineAbsence::observed_in("the daemon is not running", ""),
            Some(EngineAbsence::DockerDaemon)
        );
        for unrelated in [
            "",
            "port is already allocated",
            "Error: No such container: web",
            "level=fatal msg=\"another colima command is running\"",
        ] {
            assert_eq!(EngineAbsence::observed_in("", unrelated), None);
        }
    }
}
