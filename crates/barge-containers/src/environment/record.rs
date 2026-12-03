//! Record fields shared by file storage and caller-owned state adapters.

use std::io;

use serde::{Deserialize, Serialize};

use super::{BackendTarget, Scope};

pub(super) const SCHEMA: &str = "barge.environment.v1";

/// Opaque identity of one idle arm, suitable for fencing a scheduled reap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IdleToken([u8; 16]);

impl IdleToken {
    /// Restore a token previously returned by a release.
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }
    /// Access the token bytes for storage by the caller.
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

/// Who keeps an environment running when no run holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Retention {
    /// An explicit owner keeps the stack until stopped or retired.
    Persistent,
    /// Explicit release of the last hold can arm the idle timer.
    Held,
}

/// The lifecycle published for an environment generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum Lifecycle {
    /// Applied and attachable.
    Active,
    /// Stopped, with retained resources permitted.
    Stopped,
    /// A transition started without publishing a final state.
    Pending,
}

/// The versioned engine-specific part of the environment record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EngineRecord {
    /// Record schema selected by the state owner.
    pub schema: String,
    /// Whether the environment persists when idle.
    pub retention: Retention,
    /// Exact Compose project.
    pub project: String,
    /// Wall-clock deadline after which an idle hold can be reaped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_reap_after_epoch_ms: Option<u64>,
    /// Release identity preserved for adapters reading prior records.
    ///
    /// Standalone GC reads the current deadline under admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_reap_token: Option<String>,
    /// Activity identity preserved for adapters and refreshed on a held attach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_reap_activity: Option<[u8; 16]>,
}

impl EngineRecord {
    /// Build a record with no idle timer.
    pub fn new(schema: &str, retention: Retention, project: &str) -> Self {
        Self {
            schema: schema.to_owned(),
            retention,
            project: project.to_owned(),
            idle_reap_after_epoch_ms: None,
            idle_reap_token: None,
            idle_reap_activity: None,
        }
    }

    /// Decode an existing engine record, refusing an unexpected schema.
    pub fn decode(bytes: &[u8], schema: &str) -> io::Result<Self> {
        let record: Self = serde_json::from_slice(bytes)?;
        if record.schema != schema {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unknown environment engine schema",
            ));
        }
        Ok(record)
    }

    pub(super) fn clear_idle_timer(&mut self) {
        self.idle_reap_after_epoch_ms = None;
        self.idle_reap_token = None;
    }
}

/// A persisted environment and the exact backend it was prepared on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct EnvironmentRecord {
    /// Checkout ownership bound at publication. Older projections may omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Scope>,
    /// Monotonically increasing transition generation.
    pub generation: u64,
    /// Published lifecycle.
    pub state: Lifecycle,
    /// Caller-supplied desired render identity, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desired: Option<String>,
    /// Engine and context recorded at preparation.
    pub backend: BackendTarget,
    /// Runtime project, retention and idle state.
    pub engine: EngineRecord,
}

impl EnvironmentRecord {
    /// Build a record from resolved state, including a projection of a prior record.
    pub fn new(
        generation: u64,
        state: Lifecycle,
        desired: Option<String>,
        backend: BackendTarget,
        engine: EngineRecord,
    ) -> Self {
        Self {
            scope: None,
            generation,
            state,
            desired,
            backend,
            engine,
        }
    }

    pub(super) fn belongs_to(&self, scope: &Scope, target: &BackendTarget) -> bool {
        self.engine.project == scope.project()
            && self.backend.same_runtime(target)
            && self.scope.as_ref().is_none_or(|recorded| recorded == scope)
    }
}
