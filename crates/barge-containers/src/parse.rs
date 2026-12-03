//! Parsers for Docker and nerdctl `ps`, `inspect`, `image inspect`, and `stats`
//! output, preserving nerdctl 2.3.1 output quirks.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value as JsonValue;

/// Standard Compose project label key.
pub const COMPOSE_PROJECT_LABEL: &str = "com.docker.compose.project";
/// Standard Compose working directory label key.
pub const COMPOSE_WORKING_DIR_LABEL: &str = "com.docker.compose.project.working_dir";
/// Standard Compose service label key.
pub const COMPOSE_SERVICE_LABEL: &str = "com.docker.compose.service";
/// Standard Compose one-off container label key.
pub const COMPOSE_ONEOFF_LABEL: &str = "com.docker.compose.oneoff";

/// The `--format` template used by `ps` to emit tab-separated [`ContainerRow`] lines.
pub const PS_ROW_FORMAT: &str = "{{.Names}}\t{{.Status}}\t{{.Ports}}\t{{.Label \"com.docker.compose.project\"}}\t{{.Label \"com.docker.compose.project.working_dir\"}}\t{{.Label \"com.docker.compose.service\"}}\t{{.Label \"com.docker.compose.oneoff\"}}";

/// Output parsing failure. Messages describe the structural mismatch without
/// dumping raw workload secrets.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ParseError {
    /// JSON payload could not be decoded.
    InvalidJson(String),
    /// A `ps` row was incomplete or violated the strict inventory contract.
    InvalidRow(&'static str),
    /// A `stats` JSON line was not an object or missed a container name.
    InvalidStatsRow(&'static str),
    /// An `inspect` payload did not contain the required fields or record count.
    InvalidInspect(String),
    /// A port binding string could not be parsed.
    InvalidPortBinding(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(reason) => write!(f, "invalid engine JSON output: {reason}"),
            Self::InvalidRow(reason) => write!(f, "invalid container row: {reason}"),
            Self::InvalidStatsRow(reason) => write!(f, "invalid container stats row: {reason}"),
            Self::InvalidInspect(reason) => write!(f, "invalid inspect output: {reason}"),
            Self::InvalidPortBinding(reason) => write!(f, "invalid port binding: {reason}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// Coarse container lifecycle state parsed from `ps` status text.
///
/// Lifecycle is independent of health: a health-starting container can publish
/// ports, while callers requiring readiness still wait for health to settle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContainerLifecycle {
    /// Container process is running (`Up ...` or `running`).
    Running,
    /// Container is created and has not started (`Created`).
    Created,
    /// Container has exited or died (`Exited ...` or `Dead`).
    Exited,
    /// Container is paused (`Paused` or `Up ... (Paused)`).
    Paused,
    /// Container is restarting, starting, stopping, pausing, unpausing, or removing.
    Transitioning,
    /// Unrecognized status string.
    Unknown,
}

/// Health annotation parsed from a `ps` status string.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContainerHealth {
    /// No health annotation present.
    Unspecified,
    /// Health check is in its start period (`(health: starting)`).
    Starting,
    /// Health check is passing (`(healthy)`).
    Healthy,
    /// Health check is failing (`(unhealthy)`).
    Unhealthy,
}

/// Parsed container status preserving both the original text and typed state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContainerStatus {
    text: String,
    /// Parsed lifecycle state.
    pub lifecycle: ContainerLifecycle,
    /// Parsed health annotation.
    pub health: ContainerHealth,
}

impl ContainerStatus {
    /// The raw status text reported by the engine.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// True when the container is running and not still in `health: starting`.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.lifecycle == ContainerLifecycle::Running && self.health != ContainerHealth::Starting
    }

    /// True when the raw status text is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

impl From<String> for ContainerStatus {
    fn from(text: String) -> Self {
        let lowered = text.to_ascii_lowercase();
        let (state, annotation) = lowered.split_once(" (").unwrap_or((&lowered, ""));
        let lifecycle = match state.split_whitespace().next().unwrap_or_default() {
            "up" | "running" if annotation == "paused)" => ContainerLifecycle::Paused,
            "up" | "running" => ContainerLifecycle::Running,
            "created" => ContainerLifecycle::Created,
            "exited" | "dead" => ContainerLifecycle::Exited,
            "paused" => ContainerLifecycle::Paused,
            "restarting" | "starting" | "stopping" | "pausing" | "unpausing" | "removing" => {
                ContainerLifecycle::Transitioning
            }
            _ => ContainerLifecycle::Unknown,
        };
        let health = match annotation.trim_end_matches(')') {
            "unhealthy" => ContainerHealth::Unhealthy,
            "health: starting" => ContainerHealth::Starting,
            "healthy" => ContainerHealth::Healthy,
            _ => ContainerHealth::Unspecified,
        };
        Self {
            text,
            lifecycle,
            health,
        }
    }
}

impl From<&str> for ContainerStatus {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl AsRef<str> for ContainerStatus {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for ContainerStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// True when a `ps` status string represents a running, non-starting container.
#[must_use]
pub fn status_is_running(status: &str) -> bool {
    ContainerStatus::from(status).is_running()
}

/// True when a `ps` status string represents a created, never-started container.
#[must_use]
pub fn status_is_created(status: &str) -> bool {
    status.trim().eq_ignore_ascii_case("created")
}

/// Decoded host-to-container port range mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PortBinding {
    /// Inclusive host port range `(start, end)`.
    pub host: (u16, u16),
    /// Inclusive container port range `(start, end)`.
    pub container: (u16, u16),
    /// Whether the published address uses a `127.1.*` loopback alias.
    pub loopback_alias: bool,
}

/// One published port entry keeping both its display text and decoded binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PublishedPort {
    text: String,
    binding: Result<PortBinding, ParseError>,
}

impl PublishedPort {
    /// Raw published-port text as emitted by the engine.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Decoded port binding, or the parse error if the text was malformed.
    pub fn binding(&self) -> Result<&PortBinding, &ParseError> {
        self.binding.as_ref()
    }
}

impl From<String> for PublishedPort {
    fn from(text: String) -> Self {
        let binding = parse_port_binding(&text);
        Self { text, binding }
    }
}

impl From<&str> for PublishedPort {
    fn from(text: &str) -> Self {
        text.to_owned().into()
    }
}

impl AsRef<str> for PublishedPort {
    fn as_ref(&self) -> &str {
        &self.text
    }
}

impl fmt::Display for PublishedPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

fn parse_port_binding(text: &str) -> Result<PortBinding, ParseError> {
    let (published, container) = text.split_once("->").ok_or_else(|| {
        ParseError::InvalidPortBinding("missing `->` published-port separator".to_owned())
    })?;
    let host = parse_port_range(published.rsplit(':').next().unwrap_or_default().trim())
        .map_err(|reason| ParseError::InvalidPortBinding(format!("invalid host port: {reason}")))?;
    let container = parse_port_range(container.split('/').next().unwrap_or_default().trim())
        .map_err(|reason| {
            ParseError::InvalidPortBinding(format!("invalid container port: {reason}"))
        })?;
    Ok(PortBinding {
        host,
        container,
        loopback_alias: text.trim_start().starts_with("127.1."),
    })
}

fn parse_port_range(raw: &str) -> Result<(u16, u16), String> {
    let raw = raw.trim();
    let (start, end) = raw.split_once('-').unwrap_or((raw, raw));
    let start = start
        .trim()
        .parse::<u16>()
        .map_err(|error| error.to_string())?;
    let end = end
        .trim()
        .parse::<u16>()
        .map_err(|error| error.to_string())?;
    if start > end {
        return Err("range start exceeds range end".to_owned());
    }
    Ok((start, end))
}

/// One container row parsed from `docker ps` / `nerdctl ps` output.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerRow {
    /// Container name.
    pub container_name: String,
    /// Parsed lifecycle and health status.
    pub status: ContainerStatus,
    /// Published host-to-container port entries.
    pub ports: Vec<PublishedPort>,
    /// Compose project label, if present.
    pub project_name: Option<String>,
    /// Compose working directory label, if present.
    pub working_dir: Option<String>,
    /// Compose service label, if present.
    pub service: Option<String>,
    /// Whether the container is marked as a Compose one-off run.
    pub oneoff: bool,
}

/// Parse tab-separated or plain `ps` rows into [`ContainerRow`] entries.
///
/// # Errors
/// Returns [`ParseError::InvalidRow`] when a non-header row has an empty name
/// or empty status.
pub fn parse_container_rows(stdout: &str) -> Result<Vec<ContainerRow>, ParseError> {
    let mut rows = Vec::new();
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let Some(row) = parse_container_row(line) else {
            continue;
        };
        if row.container_name.is_empty() || row.status.is_empty() {
            return Err(ParseError::InvalidRow("missing container name or status"));
        }
        rows.push(row);
    }
    Ok(rows)
}

/// Parse a complete, project-filtered `ps` inventory for an absence or
/// reconciliation decision. Every non-empty line must carry all 7 tab-separated
/// columns, belong to `project`, name a service, and carry a valid one-off flag.
///
/// # Errors
/// Returns [`ParseError::InvalidRow`] if any row is incomplete or inconsistent.
pub fn parse_strict_project_rows(
    stdout: &str,
    project: &str,
) -> Result<Vec<ContainerRow>, ParseError> {
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let fields: Vec<_> = line.split('\t').collect();
        if fields.len() != 7
            || fields[0].trim().is_empty()
            || fields[1].trim().is_empty()
            || fields[3].trim() != project
            || fields[5].trim().is_empty()
            || !matches!(
                fields[6].trim().to_ascii_lowercase().as_str(),
                "" | "false" | "0" | "no" | "true" | "1" | "yes"
            )
        {
            return Err(ParseError::InvalidRow(
                "incomplete or inconsistent project inventory row",
            ));
        }
    }
    parse_container_rows(stdout)
}

fn parse_container_row(line: &str) -> Option<ContainerRow> {
    if line.trim().eq_ignore_ascii_case("name status") {
        return None;
    }
    if line.contains('\t') {
        let mut parts = line.splitn(7, '\t').map(str::trim);
        let mut next = || parts.next().unwrap_or_default();
        let container_name = next().to_owned();
        let status = next().into();
        let ports = next()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(PublishedPort::from)
            .collect();
        return Some(ContainerRow {
            container_name,
            status,
            ports,
            project_name: empty_to_none(Some(next().to_owned())),
            working_dir: empty_to_none(Some(next().to_owned())),
            service: empty_to_none(Some(next().to_owned())),
            oneoff: parse_oneoff_label(next()),
        });
    }
    let mut parts = line.split_whitespace();
    Some(ContainerRow {
        container_name: parts.next()?.to_owned(),
        status: parts.collect::<Vec<_>>().join(" ").into(),
        ports: Vec::new(),
        project_name: None,
        working_dir: None,
        service: None,
        oneoff: false,
    })
}

pub(crate) fn parse_oneoff_label(value: &str) -> bool {
    matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes")
}

/// Resource usage row parsed from `docker stats --format '{{json .}}'` /
/// `nerdctl stats --format '{{json .}}'`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerStats {
    /// Container name or ID.
    pub container_name: String,
    /// CPU usage percentage text.
    pub cpu_percent: Option<String>,
    /// Memory usage text.
    pub memory_usage: Option<String>,
    /// Memory percentage text.
    pub memory_percent: Option<String>,
}

/// Parse newline-delimited JSON `stats` rows.
///
/// # Errors
/// Returns [`ParseError`] if any non-empty line is not a JSON object with a
/// container name field.
pub fn parse_container_stats(stdout: &str) -> Result<Vec<ContainerStats>, ParseError> {
    let mut rows = Vec::new();
    for line in stdout.lines().filter(|line| !line.trim().is_empty()) {
        let parsed: JsonValue = serde_json::from_str(line)
            .map_err(|error| ParseError::InvalidJson(error.to_string()))?;
        let Some(object) = parsed.as_object() else {
            return Err(ParseError::InvalidStatsRow(
                "stats row is not a JSON object",
            ));
        };
        let container_name = json_string_field(object, &["Name", "name", "Container", "container"])
            .ok_or(ParseError::InvalidStatsRow(
                "stats row missing container name field",
            ))?;
        rows.push(ContainerStats {
            container_name,
            cpu_percent: json_string_field(object, &["CPUPerc", "cpu_percent", "CPU"]),
            memory_usage: json_string_field(object, &["MemUsage", "memory_usage", "Memory"]),
            memory_percent: json_string_field(object, &["MemPerc", "memory_percent"]),
        });
    }
    Ok(rows)
}

/// One mount entry from container `inspect` JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerMount {
    /// Named volume name, when `mount_type` is `"volume"`.
    pub name: Option<String>,
    /// Host path or volume source path.
    pub source: Option<String>,
    /// Container mount destination.
    pub destination: Option<String>,
    /// Engine mount type (`"bind"`, `"volume"`, `"tmpfs"`).
    pub mount_type: Option<String>,
}

/// Container identity and metadata parsed from `docker inspect` / `nerdctl inspect`.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct InspectedContainer {
    /// Canonical lowercase 64-character hexadecimal container ID.
    pub id: String,
    /// Container name with any leading `/` stripped.
    pub name: String,
    /// `State.Status` text (empty only for nerdctl 2.3.1 never-started containers).
    pub status: String,
    /// Whether `State.Running` is true.
    pub running: bool,
    /// Health reported by the engine inspect state.
    pub health: ContainerHealth,
    /// Image ID (Docker) or resolved image reference (nerdctl).
    pub image: Option<String>,
    /// Image reference recorded in `Config.Image`.
    pub image_reference: Option<String>,
    /// Working directory recorded in `Config.WorkingDir`.
    pub working_dir: Option<String>,
    /// Container labels from `Config.Labels`.
    pub labels: BTreeMap<String, String>,
    /// `com.docker.compose.project` label, if present.
    pub project: Option<String>,
    /// `com.docker.compose.service` label, if present.
    pub service: Option<String>,
    /// Whether `com.docker.compose.oneoff` is truthy.
    pub oneoff: bool,
    /// Mount entries from `Mounts`.
    pub mounts: Vec<ContainerMount>,
}

/// Controls how `State.Status` is validated during container inspection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum InspectMode {
    /// Require a non-empty `State.Status` (standard Docker/Podman/running-nerdctl shape).
    #[default]
    Standard,
    /// Accept the exact nerdctl 2.3.1 never-started container shape.
    ///
    /// nerdctl 2.3.1 only assigns `State.Status` for containers with a task
    /// process; a created-but-never-started container reports an empty
    /// `State.Status` alongside `Running: false`, `Paused: false`,
    /// `Restarting: false`, `Pid: 0`, `StartedAt: ""`, `FinishedAt: ""`, and
    /// `Error: ""`. Any other missing or non-matching field is still refused.
    AllowNerdctlNeverStarted,
}

/// Validate a full 64-character hexadecimal container ID, stripping any
/// `sha256:` prefix and normalizing to lowercase.
#[must_use]
pub fn parse_full_container_id(raw: &str) -> Option<String> {
    let id = raw.strip_prefix("sha256:").unwrap_or(raw).trim();
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    Some(id.to_ascii_lowercase())
}

/// Validate a full 64-character hexadecimal image ID, returning it in canonical
/// `sha256:<lowercase-hex>` form.
#[must_use]
pub fn parse_exact_image_id(raw: &str) -> Option<String> {
    parse_full_container_id(raw).map(|hex| format!("sha256:{hex}"))
}

/// Parse `docker image inspect` / `nerdctl image inspect` JSON into one exact
/// canonical `sha256:<hex>` image ID.
///
/// # Errors
/// Returns [`ParseError`] if the JSON is invalid, does not contain exactly one
/// image row, or carries a non-digest `Id`.
pub fn parse_image_inspect_id(stdout: &str) -> Result<String, ParseError> {
    #[derive(Deserialize)]
    struct ImageRow {
        #[serde(rename = "Id", alias = "ID", alias = "id")]
        id: String,
    }
    let rows: Vec<ImageRow> =
        serde_json::from_str(stdout).map_err(|error| ParseError::InvalidJson(error.to_string()))?;
    let [row] = rows.as_slice() else {
        return Err(ParseError::InvalidInspect(format!(
            "image inspect returned {} records; expected 1",
            rows.len()
        )));
    };
    parse_exact_image_id(&row.id).ok_or_else(|| {
        ParseError::InvalidInspect("image inspect Id is not a 64-character hex digest".to_owned())
    })
}

/// Parse `docker inspect` / `nerdctl inspect` JSON for exactly one container.
///
/// # Errors
/// Returns [`ParseError`] if the JSON is invalid, does not contain exactly one
/// container, or lacks a valid 64-char ID, container name, or valid `State`.
pub fn parse_inspected_container(
    stdout: &str,
    mode: InspectMode,
) -> Result<InspectedContainer, ParseError> {
    let records: Vec<InspectRecord> =
        serde_json::from_str(stdout).map_err(|error| ParseError::InvalidJson(error.to_string()))?;
    if records.len() != 1 {
        return Err(ParseError::InvalidInspect(format!(
            "inspect returned {} records; expected 1",
            records.len()
        )));
    }
    let Some(record) = records.into_iter().next() else {
        return Err(ParseError::InvalidInspect(
            "inspect returned no records".to_owned(),
        ));
    };
    decode_inspect_record(record, mode)
}

/// Parse `docker inspect` / `nerdctl inspect` JSON for zero or more containers.
///
/// # Errors
/// Returns [`ParseError`] if the JSON is invalid or any record fails validation.
pub fn parse_inspected_containers(
    stdout: &str,
    mode: InspectMode,
) -> Result<Vec<InspectedContainer>, ParseError> {
    let records: Vec<InspectRecord> =
        serde_json::from_str(stdout).map_err(|error| ParseError::InvalidJson(error.to_string()))?;
    records
        .into_iter()
        .map(|record| decode_inspect_record(record, mode))
        .collect()
}

/// Infer the host path corresponding to `Config.WorkingDir` by matching against
/// the longest bind-mount destination prefix.
#[must_use]
pub fn infer_host_working_dir(inspected: &InspectedContainer) -> Option<String> {
    let container_working_dir = inspected
        .working_dir
        .as_deref()
        .filter(|value| !value.is_empty())?;
    inspected
        .mounts
        .iter()
        .filter(|mount| mount.mount_type.as_deref() == Some("bind"))
        .filter_map(|mount| {
            let source = mount.source.as_deref()?;
            let destination = mount.destination.as_deref()?;
            if container_working_dir == destination {
                return Some((destination.len(), source.to_owned()));
            }
            let prefix = format!("{destination}/");
            container_working_dir.strip_prefix(&prefix).map(|suffix| {
                (
                    destination.len(),
                    Path::new(source).join(suffix).display().to_string(),
                )
            })
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, host_path)| host_path)
}

fn decode_inspect_record(
    record: InspectRecord,
    mode: InspectMode,
) -> Result<InspectedContainer, ParseError> {
    let id = parse_full_container_id(record.id.as_deref().unwrap_or("")).ok_or_else(|| {
        ParseError::InvalidInspect(
            "inspect Id is not a full 64-character hexadecimal container id".to_owned(),
        )
    })?;
    let name = record
        .name
        .as_deref()
        .map(|value| value.trim_start_matches('/').to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ParseError::InvalidInspect("inspect record missing container name".to_owned())
        })?;
    let (status, running) = match mode {
        InspectMode::AllowNerdctlNeverStarted => {
            let state = record.state.as_ref().ok_or_else(|| {
                ParseError::InvalidInspect("inspect record missing State".to_owned())
            })?;
            let non_empty_status = state
                .status
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if let Some(status) = non_empty_status {
                (status.to_owned(), state.running.unwrap_or(false))
            } else if state.is_nerdctl_never_started() {
                (String::new(), false)
            } else {
                return Err(ParseError::InvalidInspect(
                    "inspect State is neither populated nor the exact nerdctl never-started shape"
                        .to_owned(),
                ));
            }
        }
        InspectMode::Standard => {
            let status = record
                .state
                .as_ref()
                .and_then(|state| state.status.as_deref())
                .unwrap_or("")
                .trim()
                .to_owned();
            if status.is_empty() {
                return Err(ParseError::InvalidInspect(
                    "inspect record missing State.Status".to_owned(),
                ));
            }
            let running = record
                .state
                .as_ref()
                .and_then(|state| state.running)
                .unwrap_or(false);
            (status, running)
        }
    };
    let health = match record
        .state
        .as_ref()
        .and_then(|state| state.health.as_ref())
        .and_then(|health| health.status.as_deref())
    {
        Some("healthy") => ContainerHealth::Healthy,
        Some("unhealthy") => ContainerHealth::Unhealthy,
        Some("starting") => ContainerHealth::Starting,
        _ => ContainerHealth::Unspecified,
    };
    let config = record.config;
    let labels = config
        .as_ref()
        .and_then(|cfg| cfg.labels.clone())
        .unwrap_or_default();
    let image_reference = config
        .as_ref()
        .and_then(|cfg| empty_to_none(cfg.image.clone()));
    let working_dir = config.and_then(|cfg| empty_to_none(cfg.working_dir));
    let project = label_value(&labels, COMPOSE_PROJECT_LABEL);
    let service = label_value(&labels, COMPOSE_SERVICE_LABEL);
    let oneoff = label_value(&labels, COMPOSE_ONEOFF_LABEL)
        .map(|value| parse_oneoff_label(&value))
        .unwrap_or(false);
    let mounts = record
        .mounts
        .into_iter()
        .map(|mount| ContainerMount {
            name: empty_to_none(mount.name),
            source: empty_to_none(mount.source),
            destination: empty_to_none(mount.destination),
            mount_type: empty_to_none(mount.mount_type),
        })
        .collect();
    Ok(InspectedContainer {
        id,
        name,
        status,
        running,
        health,
        image: empty_to_none(record.image),
        image_reference,
        working_dir,
        labels,
        project,
        service,
        oneoff,
        mounts,
    })
}

fn label_value(labels: &BTreeMap<String, String>, key: &str) -> Option<String> {
    labels
        .get(key)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn empty_to_none(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn json_string_field(object: &serde_json::Map<String, JsonValue>, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        object
            .get(*key)
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

#[derive(Deserialize)]
struct InspectRecord {
    #[serde(rename = "Id", alias = "ID", alias = "id")]
    id: Option<String>,
    #[serde(rename = "Name", alias = "name")]
    name: Option<String>,
    #[serde(rename = "Image", alias = "image")]
    image: Option<String>,
    #[serde(rename = "State")]
    state: Option<InspectState>,
    #[serde(rename = "Config")]
    config: Option<InspectConfig>,
    #[serde(rename = "Mounts", default)]
    mounts: Vec<InspectMount>,
}

#[derive(Deserialize)]
struct InspectState {
    #[serde(rename = "Status", alias = "status")]
    status: Option<String>,
    #[serde(rename = "Running", alias = "running")]
    running: Option<bool>,
    #[serde(rename = "Health")]
    health: Option<InspectHealth>,
    #[serde(rename = "Paused")]
    paused: Option<bool>,
    #[serde(rename = "Restarting")]
    restarting: Option<bool>,
    #[serde(rename = "Pid")]
    pid: Option<i64>,
    #[serde(rename = "StartedAt")]
    started_at: Option<String>,
    #[serde(rename = "FinishedAt")]
    finished_at: Option<String>,
    #[serde(rename = "Error")]
    error: Option<String>,
}

#[derive(Deserialize)]
struct InspectHealth {
    #[serde(rename = "Status")]
    status: Option<String>,
}

impl InspectState {
    /// Every never-started field stated explicitly, as nerdctl 2.3.1 reports a
    /// created container with no task process: empty status, no process, no
    /// start or finish time, and no error. A missing field is unknown, not
    /// never-started.
    fn is_nerdctl_never_started(&self) -> bool {
        self.status.as_deref() == Some("")
            && self.running == Some(false)
            && self.paused == Some(false)
            && self.restarting == Some(false)
            && self.pid == Some(0)
            && self.started_at.as_deref() == Some("")
            && self.finished_at.as_deref() == Some("")
            && self.error.as_deref() == Some("")
    }
}

#[derive(Deserialize)]
struct InspectConfig {
    #[serde(rename = "Labels", default)]
    labels: Option<BTreeMap<String, String>>,
    #[serde(rename = "WorkingDir")]
    working_dir: Option<String>,
    #[serde(rename = "Image")]
    image: Option<String>,
}

#[derive(Deserialize)]
struct InspectMount {
    #[serde(rename = "Type", alias = "type")]
    mount_type: Option<String>,
    #[serde(rename = "Name", alias = "name", default)]
    name: Option<String>,
    #[serde(rename = "Source", alias = "source")]
    source: Option<String>,
    #[serde(rename = "Destination", alias = "destination")]
    destination: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL_ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn parse_container_rows_handles_tab_separated_plain_and_headers() {
        let input = "\
NAME STATUS\n\
demo-app-1\tUp 2 minutes (healthy)\t0.0.0.0:18080->80/tcp, 127.1.0.1:5432->5432/tcp\tdemo-web\t/tmp/demo\tapp\tfalse\n\
demo-run-1\tExited (0) 1 second ago\t\tdemo-web\t/tmp/demo\tapp\tTrue\n";
        let rows = parse_container_rows(input).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].container_name, "demo-app-1");
        assert_eq!(rows[0].status.lifecycle, ContainerLifecycle::Running);
        assert_eq!(rows[0].status.health, ContainerHealth::Healthy);
        assert!(rows[0].status.is_running());
        assert_eq!(rows[0].ports.len(), 2);
        assert_eq!(rows[0].ports[0].binding().unwrap().host, (18080, 18080));
        assert!(rows[0].ports[1].binding().unwrap().loopback_alias);
        assert!(!rows[0].oneoff);

        assert_eq!(rows[1].status.lifecycle, ContainerLifecycle::Exited);
        assert!(!rows[1].status.is_running());
        assert!(rows[1].oneoff);
    }

    #[test]
    fn strict_project_rows_rejects_incomplete_or_mismatched_rows() {
        assert!(parse_strict_project_rows("app Up\n", "demo").is_err());
        assert!(parse_strict_project_rows("app\tUp\t\tdemo\t/tmp\t\tfalse\n", "demo").is_err());
        assert!(parse_strict_project_rows("app\tUp\t\tother\t/tmp\tapp\tfalse\n", "demo").is_err());
        assert!(parse_strict_project_rows("", "demo").unwrap().is_empty());
        let ok = parse_strict_project_rows("app\tUp\t\tdemo\t/tmp\tapp\tfalse\n", "demo").unwrap();
        assert_eq!(ok.len(), 1);
    }

    #[test]
    fn status_classification_covers_lifecycle_and_health_matrix() {
        assert!(status_is_running("Up 10 seconds"));
        assert!(status_is_running("Up (healthy)"));
        assert!(status_is_running("running"));
        assert!(!status_is_running("Up 10 seconds (health: starting)"));
        assert!(!status_is_running("Up 10 seconds (Paused)"));
        assert!(!status_is_running("Created"));
        assert!(!status_is_running("Restarting (1) 2 seconds ago"));
        assert!(status_is_created("Created"));
        assert!(status_is_created(" created "));
        assert!(!status_is_created("Up 2 seconds"));
    }

    #[test]
    fn parse_container_stats_reads_json_lines() {
        let stats = parse_container_stats(
            r#"{"Name":"demo-app-1","CPUPerc":"1.25%","MemUsage":"12.4MiB / 8GiB","MemPerc":"0.15%"}"#,
        )
        .unwrap();
        assert_eq!(stats.len(), 1);
        assert_eq!(stats[0].container_name, "demo-app-1");
        assert_eq!(stats[0].cpu_percent.as_deref(), Some("1.25%"));
        assert_eq!(stats[0].memory_usage.as_deref(), Some("12.4MiB / 8GiB"));
        assert_eq!(stats[0].memory_percent.as_deref(), Some("0.15%"));
    }

    #[test]
    fn inspect_decodes_health_independently_of_lifecycle() {
        for (health, expected) in [
            ("starting", ContainerHealth::Starting),
            ("unhealthy", ContainerHealth::Unhealthy),
            ("healthy", ContainerHealth::Healthy),
            ("none", ContainerHealth::Unspecified),
        ] {
            let input = format!(
                r#"[{{"Id":"{FULL_ID}","Name":"/web","State":{{"Status":"running","Running":true,"Health":{{"Status":"{health}"}}}}}}]"#
            );
            let inspected = parse_inspected_container(&input, InspectMode::Standard).unwrap();
            assert!(inspected.running);
            assert_eq!(inspected.status, "running");
            assert_eq!(inspected.health, expected, "{health}");
        }
    }

    #[test]
    fn nerdctl_2_3_1_never_started_inspect_quirk_is_handled_strictly() {
        let never_started = format!(
            r#"[{{
              "Id": "{FULL_ID}",
              "Name": "/demo-builder-1",
              "State": {{
                "Status": "", "Running": false, "Paused": false, "Restarting": false,
                "Pid": 0, "ExitCode": 0, "Error": "", "StartedAt": "", "FinishedAt": ""
              }},
              "Config": {{
                "WorkingDir": "/workspace/sub",
                "Image": "rust:1.85",
                "Labels": {{
                  "com.docker.compose.project": "demo",
                  "com.docker.compose.service": "builder",
                  "com.docker.compose.oneoff": "False"
                }}
              }},
              "Mounts": [
                {{"Type": "bind", "Source": "/host/repo", "Destination": "/workspace"}}
              ]
            }}]"#
        );
        // Standard mode refuses an empty State.Status.
        assert!(parse_inspected_container(&never_started, InspectMode::Standard).is_err());

        // Never-started mode accepts the exact nerdctl 2.3.1 shape.
        let inspected =
            parse_inspected_container(&never_started, InspectMode::AllowNerdctlNeverStarted)
                .unwrap();
        assert_eq!(inspected.id, FULL_ID);
        assert_eq!(inspected.name, "demo-builder-1");
        assert_eq!(inspected.status, "");
        assert!(!inspected.running);
        assert_eq!(inspected.service.as_deref(), Some("builder"));
        assert_eq!(
            infer_host_working_dir(&inspected).as_deref(),
            Some("/host/repo/sub")
        );

        // Missing a State field is rejected even in AllowNerdctlNeverStarted mode.
        let incomplete = format!(
            r#"[{{"Id":"{FULL_ID}","Name":"/demo","State":{{"Status":"","Running":false}}}}]"#
        );
        assert!(
            parse_inspected_container(&incomplete, InspectMode::AllowNerdctlNeverStarted).is_err()
        );
    }

    #[test]
    fn parse_image_inspect_id_requires_single_exact_digest() {
        let raw = format!(r#"[{{"Id":"sha256:{FULL_ID}"}}]"#);
        assert_eq!(
            parse_image_inspect_id(&raw).unwrap(),
            format!("sha256:{FULL_ID}")
        );
        assert!(parse_image_inspect_id("[]").is_err());
        assert!(parse_image_inspect_id(r#"[{"Id":"short"}]"#).is_err());
    }
}
