//! Classify Docker Compose progress and nerdctl's structured log messages.

use crate::{parse::parse_full_container_id, Environment};

/// One reported transition for an image, build or service container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProgressKind {
    /// nerdctl is checking whether an image needs a pull.
    EnsuringImage,
    /// Image pull in progress.
    Pulling,
    /// Image pull completed.
    Pulled,
    /// Image build in progress.
    Building,
    /// Image build completed.
    Built,
    /// Container creation in progress.
    Creating,
    /// Container created, before startup.
    Created,
    /// Container replacement in progress.
    Recreating,
    /// Container replaced.
    Recreated,
    /// Container startup in progress.
    Starting,
    /// Container started.
    Started,
    /// Container stop in progress.
    Stopping,
    /// Container stopped, before possible removal.
    Stopped,
    /// Container removal in progress.
    Removing,
    /// Container removed.
    Removed,
}

impl ProgressKind {
    /// Whether this transition completes a pull, build, activation or teardown step.
    pub fn is_final(self) -> bool {
        matches!(
            self,
            Self::Pulled | Self::Built | Self::Recreated | Self::Started | Self::Removed
        )
    }

    /// Whether the transition belongs to a stop or removal.
    pub fn is_teardown(self) -> bool {
        matches!(
            self,
            Self::Stopping | Self::Stopped | Self::Removing | Self::Removed
        )
    }

    fn parse(word: &str) -> Option<Self> {
        Some(
            match word
                .trim_end_matches(['.', '…'])
                .to_ascii_lowercase()
                .as_str()
            {
                "pulling" | "pull" => Self::Pulling,
                "pulled" => Self::Pulled,
                "building" | "build" => Self::Building,
                "built" => Self::Built,
                "creating" | "create" => Self::Creating,
                "created" => Self::Created,
                "recreating" | "re-creating" | "recreate" => Self::Recreating,
                "recreated" | "re-created" => Self::Recreated,
                "starting" | "start" => Self::Starting,
                "started" => Self::Started,
                "stopping" | "stop" => Self::Stopping,
                "stopped" => Self::Stopped,
                "removing" | "remove" => Self::Removing,
                "removed" => Self::Removed,
                _ => return None,
            },
        )
    }
}

/// Typed progress from one Compose client output line.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProgressEvent {
    /// Reported transition.
    pub kind: ProgressKind,
    /// Image reference, build service or runtime container name.
    pub subject: String,
}

impl ProgressEvent {
    /// Resolve a generated container name to a service. An image reference
    /// or a name outside the project's naming pattern is returned as printed.
    pub fn service(&self, project: &str) -> &str {
        if matches!(
            self.kind,
            ProgressKind::EnsuringImage | ProgressKind::Pulling | ProgressKind::Pulled
        ) {
            return &self.subject;
        }
        self.subject
            .strip_prefix(project)
            .and_then(|rest| rest.strip_prefix(['-', '_']))
            .and_then(|rest| rest.rsplit_once(['-', '_']))
            .filter(|(service, index)| {
                !service.is_empty()
                    && !index.is_empty()
                    && index.bytes().all(|byte| byte.is_ascii_digit())
            })
            .map_or(&self.subject, |(service, _)| service)
    }
}

/// Read a per-service transition, ignoring application logs, warning prose,
/// networks and volumes.
pub fn parse_progress(line: &str) -> Option<ProgressEvent> {
    let plain = strip_ansi(line);
    let mut message = plain.trim();
    let decoded;
    if message.starts_with("time=") {
        let (level, msg) = message.split_once(" msg=")?;
        if !level.ends_with("level=info") {
            return None;
        }
        decoded = serde_json::from_str::<String>(msg).ok()?;
        message = &decoded;
    } else if let Some(log) = message.strip_prefix("INFO[") {
        message = log.split_once(']')?.1;
    }
    let mut words = message
        .trim_start_matches(|ch: char| ch.is_whitespace() || "✔✘!⣿⠿.".contains(ch))
        .split_whitespace();
    let first = words.next()?;
    let second = words.next()?;
    let (kind, subject) = match words.next() {
        None => (ProgressKind::parse(second)?, first),
        Some(third) if words.next().is_none() => {
            if is_subject_prefix(first) {
                (ProgressKind::parse(third)?, second)
            } else if is_subject_prefix(second) {
                let kind = if first == "Ensuring" && second == "image" {
                    ProgressKind::EnsuringImage
                } else {
                    ProgressKind::parse(first)?
                };
                (kind, third)
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let subject = subject.trim_matches('"');
    if subject.is_empty()
        || !subject
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.@:/+[]".contains(&byte))
    {
        return None;
    }
    Some(ProgressEvent {
        kind,
        subject: subject.to_owned(),
    })
}

fn is_subject_prefix(word: &str) -> bool {
    matches!(
        word,
        "Container" | "Image" | "Service" | "container" | "image" | "service"
    )
}

fn strip_ansi(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
        } else {
            plain.push(ch);
        }
    }
    plain
}

const MAX_LINE: usize = 16 * 1024;

pub(super) struct Observer<'a, F> {
    env: &'a Environment,
    callback: &'a mut F,
    line: Vec<u8>,
    oversized: bool,
    conflict: Option<NameConflict>,
}

impl<'a, F: FnMut(ProgressEvent)> Observer<'a, F> {
    pub(super) fn new(env: &'a Environment, callback: &'a mut F) -> Self {
        Self {
            env,
            callback,
            line: Vec::new(),
            oversized: false,
            conflict: None,
        }
    }

    pub(super) fn accept(&mut self, chunk: &[u8]) {
        for part in chunk.split_inclusive(|&byte| byte == b'\n' || byte == b'\r') {
            let ended = part.ends_with(b"\n") || part.ends_with(b"\r");
            if !self.oversized && self.line.len() + part.len() <= MAX_LINE {
                self.line.extend_from_slice(part);
            } else {
                self.oversized = true;
            }
            if ended {
                self.report();
            }
        }
    }

    pub(super) fn finish(mut self) -> Option<NameConflict> {
        self.report();
        self.conflict
    }

    fn report(&mut self) {
        if !self.oversized {
            if let Ok(line) = std::str::from_utf8(&self.line) {
                if self.conflict.is_none() {
                    self.conflict = name_store_conflict(line);
                }
                if let Some(event) = parse_progress(line) {
                    if !self
                        .env
                        .0
                        .values()
                        .any(|value| !value.is_empty() && event.subject.contains(value))
                    {
                        (self.callback)(event);
                    }
                }
            }
        }
        self.line.clear();
        self.oversized = false;
    }
}

pub(super) struct NameConflict {
    pub(super) name: String,
    pub(super) id: String,
}

fn name_store_conflict(line: &str) -> Option<NameConflict> {
    let (prefix, suffix) = line.split_once(" is already used by ID ")?;
    let (_, name) = prefix.rsplit_once("name ")?;
    let name = name.trim_matches(['"', '\\']);
    crate::cli_support::validate_name(name).ok()?;
    let suffix = suffix.trim_start_matches(['"', '\\', ' ']);
    let end = suffix
        .find(|ch: char| !ch.is_ascii_hexdigit())
        .unwrap_or(suffix.len());
    Some(NameConflict {
        name: name.to_owned(),
        id: parse_full_container_id(&suffix[..end])?,
    })
}
