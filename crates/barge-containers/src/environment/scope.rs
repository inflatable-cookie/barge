//! Checkout identity and runtime ownership conventions.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::parse::COMPOSE_PROJECT_LABEL;

use super::record_file::{self, Directory, Publish};

/// The engine label shared with the container lease API.
pub use crate::leases::BARGE_LEASE_LABEL as LEASE_LABEL;
const COMPOSE_WORKDIR_LABEL: &str = "com.docker.compose.project.working_dir";
const MAX_TOKEN_BYTES: usize = 64;

/// A caller-selected prefix for the labels Barge reads and recognizes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LabelNamespace(String);

/// Labels used by generated Compose projects and standalone resources.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Label {
    /// Checkout generation token.
    Scope,
    /// Managed resource marker.
    Managed,
    /// Compose project.
    Project,
    /// Backend profile, if stamped by the caller.
    Profile,
    /// Canonical checkout path.
    Checkout,
    /// Caller-defined owner.
    Owner,
    /// Keep a labelled volume during retirement.
    Persist,
    /// Service name on standalone resources.
    Service,
    /// Declared volume name.
    VolumeName,
    /// Mount destination for a labelled volume.
    MountTarget,
    /// Repository root for a labelled resource.
    RepoRoot,
    /// Render fingerprint for a shared service.
    SharedRender,
    /// Shared lease identifier.
    Lease,
}

impl LabelNamespace {
    /// Construct a namespace such as `com.example`, without a trailing dot.
    pub fn new(prefix: &str) -> io::Result<Self> {
        if !prefix.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        }) || prefix == "com.docker.compose"
            || prefix == "barge"
        {
            return Err(invalid("invalid or reserved label namespace"));
        }
        Ok(Self(prefix.to_owned()))
    }

    /// Return the engine key for a label.
    pub fn key(&self, label: Label) -> String {
        let suffix = match label {
            Label::Scope => "scope",
            Label::Managed => "managed",
            Label::Project => "project",
            Label::Profile => "profile",
            Label::Checkout => "checkout",
            Label::Owner => "owner",
            Label::Persist => "persist",
            Label::Service => "service",
            Label::VolumeName => "volume-name",
            Label::MountTarget => "mount-target",
            Label::RepoRoot => "repo-root",
            Label::SharedRender => "shared-render",
            Label::Lease => return LEASE_LABEL.to_owned(),
        };
        format!("{}.{suffix}", self.0)
    }

    /// Read a label using the configured namespace.
    pub fn value<'labels>(
        &self,
        labels: &'labels BTreeMap<String, String>,
        label: Label,
    ) -> Option<&'labels str> {
        labels.get(&self.key(label)).map(String::as_str)
    }

    /// Whether an object is labelled as persistent data.
    pub fn is_persistent(&self, labels: &BTreeMap<String, String>) -> bool {
        self.value(labels, Label::Persist)
            .is_some_and(|value| value.eq_ignore_ascii_case("true"))
    }
}

/// A stable checkout generation, encoded as the original 32 hex digits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct ScopeId(String);

impl ScopeId {
    /// Parse a persisted identity, preserving its case and trimming whitespace.
    pub fn parse(value: &str) -> io::Result<Self> {
        let value = value.trim();
        if value.len() != 32 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid scope token",
            ));
        }
        Ok(Self(value.to_owned()))
    }

    /// Read an existing identity without allocating one.
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        decode_token(record_file::read(path, MAX_TOKEN_BYTES)?)
    }

    /// Publish a new token once, or adopt the winner of a concurrent publish.
    ///
    /// The caller resolves the token path and creates its parent directory.
    pub fn load_or_create(path: &Path) -> io::Result<Self> {
        let (parent, name) = record_file::split(path)?;
        let dir = Directory::open(parent)?;
        if let Some(existing) = decode_token(dir.read(name, MAX_TOKEN_BYTES)?)? {
            return Ok(existing);
        }
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        match dir.publish(name, token.as_bytes(), Publish::IfAbsent) {
            Ok(()) => Ok(Self(token)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                decode_token(dir.read(name, MAX_TOKEN_BYTES)?)?.ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "published scope token disappeared")
                })
            }
            Err(error) => Err(error),
        }
    }

    /// Original token, suitable for the runtime scope label.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for ScopeId {
    type Error = io::Error;

    fn try_from(value: String) -> io::Result<Self> {
        Self::parse(&value)
    }
}

fn decode_token(bytes: Option<Vec<u8>>) -> io::Result<Option<ScopeId>> {
    bytes
        .map(|bytes| {
            let value = std::str::from_utf8(&bytes).map_err(io::Error::other)?;
            ScopeId::parse(value)
        })
        .transpose()
}

/// The exact project and checkout generation authorized for one environment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    project: String,
    checkout: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<ScopeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lease: Option<String>,
}

impl Scope {
    /// Use a Compose project and an already resolved, absolute checkout path.
    ///
    /// A caller may supply a deleted checkout's original path for retirement.
    pub fn new(project: &str, checkout: &Path, id: Option<ScopeId>) -> io::Result<Self> {
        if !project
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            || !project
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_".contains(&b))
            || project.len() > 200
            || !checkout.is_absolute()
            || checkout.to_str().is_none_or(|s| s.contains('\0'))
        {
            return Err(invalid("invalid Compose project or absolute checkout path"));
        }
        Ok(Self {
            project: project.to_owned(),
            checkout: checkout.to_owned(),
            id,
            profile: None,
            owner: None,
            lease: None,
        })
    }

    /// Add a required profile label to the ownership proof.
    pub fn with_profile(mut self, profile: &str) -> io::Result<Self> {
        self.profile = Some(coordinate(profile)?);
        Ok(self)
    }

    /// Add a required caller owner label to the ownership proof.
    pub fn with_owner(mut self, owner: &str) -> io::Result<Self> {
        self.owner = Some(coordinate(owner)?);
        Ok(self)
    }

    /// Authorize resources on a lease the caller currently holds.
    pub fn with_lease(mut self, lease: &str) -> io::Result<Self> {
        self.lease = Some(coordinate(lease)?);
        Ok(self)
    }

    /// Exact Compose project.
    pub fn project(&self) -> &str {
        &self.project
    }

    /// Original canonical checkout path.
    pub fn checkout(&self) -> &Path {
        &self.checkout
    }

    /// Persisted scope token for an isolated checkout.
    pub fn id(&self) -> Option<&ScopeId> {
        self.id.as_ref()
    }

    /// Ownership labels callers can stamp on rendered resources.
    pub fn labels(&self, namespace: &LabelNamespace) -> BTreeMap<String, String> {
        let mut labels = BTreeMap::from([
            (namespace.key(Label::Project), self.project.clone()),
            (
                namespace.key(Label::Checkout),
                self.checkout.display().to_string(),
            ),
            (namespace.key(Label::Managed), "true".to_owned()),
        ]);
        for (key, value) in [
            (Label::Scope, self.id.as_ref().map(ScopeId::as_str)),
            (Label::Profile, self.profile.as_deref()),
            (Label::Owner, self.owner.as_deref()),
            (Label::Lease, self.lease.as_deref()),
        ] {
            if let Some(value) = value {
                labels.insert(namespace.key(key), value.to_owned());
            }
        }
        labels
    }

    /// Check a runtime object's exact project and checkout ownership labels.
    ///
    /// Unscoped legacy Compose containers may supply the standard working
    /// directory label in place of a checkout label.
    pub fn owns(&self, namespace: &LabelNamespace, labels: &BTreeMap<String, String>) -> bool {
        let value = |label| namespace.value(labels, label);
        let checkout = value(Label::Checkout).or_else(|| {
            self.id
                .is_none()
                .then(|| labels.get(COMPOSE_WORKDIR_LABEL).map(String::as_str))
                .flatten()
        });
        self.project_matches(namespace, labels)
            && value(Label::Managed).is_none_or(|marked| marked == "true")
            && checkout.is_some_and(|path| Path::new(path) == self.checkout)
            && value(Label::Scope).map(str::trim) == self.id.as_ref().map(ScopeId::as_str)
            && value(Label::Profile) == self.profile.as_deref()
            && value(Label::Owner) == self.owner.as_deref()
            && value(Label::Lease) == self.lease.as_deref()
    }

    pub(super) fn project_matches(
        &self,
        namespace: &LabelNamespace,
        labels: &BTreeMap<String, String>,
    ) -> bool {
        labels.get(COMPOSE_PROJECT_LABEL) == Some(&self.project)
            && namespace
                .value(labels, Label::Project)
                .is_none_or(|project| project == self.project)
    }

    pub(super) fn standard_labels_only(
        &self,
        namespace: &LabelNamespace,
        labels: &BTreeMap<String, String>,
    ) -> bool {
        self.profile.is_none()
            && self.owner.is_none()
            && self.lease.is_none()
            && self.project_matches(namespace, labels)
            && labels
                .keys()
                .all(|key| key.starts_with("com.docker.compose."))
    }

    pub(super) fn validate(&self) -> io::Result<()> {
        Self::new(&self.project, &self.checkout, self.id.clone())?;
        for value in [&self.profile, &self.owner, &self.lease]
            .into_iter()
            .flatten()
        {
            coordinate(value)?;
        }
        Ok(())
    }
}

fn coordinate(value: &str) -> io::Result<String> {
    if value.trim().is_empty() || value.contains('\0') {
        return Err(invalid("empty or invalid ownership coordinate"));
    }
    Ok(value.to_owned())
}

/// Whether a volume uses the project's Docker or nerdctl generated name.
pub fn named_volume_belongs_to(name: &str, project: &str) -> bool {
    !project.is_empty()
        && name
            .strip_prefix(project)
            .and_then(|rest| rest.strip_prefix(['-', '_']))
            .is_some_and(|suffix| !suffix.is_empty())
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_volume_names_require_a_boundary_and_suffix() {
        assert!(named_volume_belongs_to("c2raed464-cache-data", "c2raed464"));
        assert!(named_volume_belongs_to(
            "app-web-wt-abcdef012345_db-data",
            "app-web-wt-abcdef012345"
        ));
        for name in ["app-web", "app-web-", "app-webx-data", "efv-1234"] {
            assert!(!named_volume_belongs_to(name, "app-web"), "{name}");
        }
    }

    #[test]
    fn load_and_create_preserve_legacy_case_and_refuse_invalid_identity() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime-scope");
        assert_eq!(ScopeId::load(&path).unwrap(), None);
        let token = "0123456789abcdefABCDEF0123456789";
        std::fs::write(&path, format!("{token}\n")).unwrap();
        assert_eq!(ScopeId::load_or_create(&path).unwrap().as_str(), token);
        std::fs::write(&path, "").unwrap();
        assert!(ScopeId::load_or_create(&path).is_err());
    }

    #[test]
    fn scope_token_load_and_create_keep_following_ancestor_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        let records = target.join("records");
        std::fs::create_dir_all(&records).unwrap();
        let linked = dir.path().join("linked");
        std::os::unix::fs::symlink(&target, &linked).unwrap();
        let path = linked.join("records/runtime-scope");

        let created = ScopeId::load_or_create(&path).unwrap();
        assert_eq!(ScopeId::load(&path).unwrap(), Some(created));
        assert!(records.join("runtime-scope").exists());
    }

    #[test]
    fn concurrent_creators_all_adopt_one_complete_token() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("runtime-scope");
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|thread| {
            let creators: Vec<_> = (0..4)
                .map(|_| {
                    thread.spawn(|| {
                        barrier.wait();
                        ScopeId::load_or_create(&path).unwrap()
                    })
                })
                .collect();
            for creator in creators {
                assert_eq!(Some(creator.join().unwrap()), ScopeId::load(&path).unwrap());
            }
        });
    }
}
