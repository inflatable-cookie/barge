//! Roots: a directory Barge created inside an area, its marker, and what a
//! listing reports about it.

use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::os::TreeSize;
use crate::state::publish;

/// The schema name of a root marker.
pub(crate) const ROOT_SCHEMA: &str = "barge.root/1";
/// The schema name of an adopted root marker with a recorded folder.
pub(crate) const ADOPTED_ROOT_SCHEMA: &str = "barge.root/2";

/// The marker file that makes a folder a Barge-owned root.
pub(crate) const MARKER_NAME: &str = ".barge-root.json";

/// The hidden sibling a root is built in before it is published under its
/// final name (`<prefix><id>`). A crash leaves one of these behind; it is
/// never listed as a root, and maintain reaps it like a straggler.
pub(crate) const CREATING_PREFIX: &str = ".barge-creating-";

const MAX_ID: usize = 64;
const MINT_ID_BYTES: usize = 8;
const MAX_LABEL: usize = 32;

/// A root's marker: the area it belongs to, its ID, its label and when it was
/// created. It is the only claim Barge accepts as ownership.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RootMarker {
    pub schema: String,
    /// `<namespace>/<area>`.
    pub area: String,
    pub id: String,
    pub label: String,
    pub created_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_unix_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: crate::Extra,
}

/// A root Barge created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Root {
    pub id: String,
    pub label: String,
    pub path: PathBuf,
    /// The root's actual directory name, which can differ from its label and ID.
    pub folder: String,
    pub created_unix_ms: u64,
    pub expires_unix_ms: Option<u64>,
}

impl Root {
    /// Whether this root's expiry has passed at `now_unix_ms`.
    pub fn is_expired(&self, now_unix_ms: u64) -> bool {
        self.expires_unix_ms
            .is_some_and(|expires| expires <= now_unix_ms)
    }
}

/// One root in an area listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RootInfo {
    pub id: String,
    pub label: String,
    pub path: PathBuf,
    pub created_unix_ms: u64,
    pub last_used_unix_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_unix_ms: Option<u64>,
    pub held: bool,
    pub pinned: bool,
    /// Root tree size, or zero when using `Area::list_without_bytes`.
    pub bytes: u64,
    /// True when the tree size could not be measured exactly: an entry could not
    /// be read, or the tree is deeper than the walk goes.
    pub bytes_approximate: bool,
    /// True when the root lives on the volume; false in the area's fallback.
    pub on_volume: bool,
}

impl RootInfo {
    /// True when nothing holds the root and no pin protects it.
    pub fn idle_and_unpinned(&self) -> bool {
        !self.held && !self.pinned
    }
}

/// A folder Barge will not delete: no marker, an unparsable marker, or a marker
/// that names another area.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Straggler {
    pub path: PathBuf,
    pub reason: String,
}

/// What an area contains.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Listing {
    pub roots: Vec<RootInfo>,
    pub stragglers: Vec<Straggler>,
}

impl Listing {
    pub fn bytes(&self) -> u64 {
        self.roots.iter().map(|root| root.bytes).sum()
    }

    pub fn get(&self, id: &str) -> Option<&RootInfo> {
        self.roots.iter().find(|root| root.id == id)
    }
}

/// The result of reading a marker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MarkerRead {
    Missing,
    Invalid(String),
    Valid(RootMarker),
}

/// Read the marker in `folder`.
pub(crate) fn read_marker(folder: &Path) -> MarkerRead {
    read_marker_opened(crate::os::open_marker(folder, MARKER_NAME), folder)
}

/// Read the marker through an already open folder, so the ownership check names
/// the folder the caller then acts on.
pub(crate) fn read_marker_in(directory: &File, folder: &Path) -> MarkerRead {
    read_marker_opened(crate::os::open_marker_at(directory, MARKER_NAME), folder)
}

fn read_marker_opened(opened: std::io::Result<File>, folder: &Path) -> MarkerRead {
    let path = folder.join(MARKER_NAME);
    let bytes = match opened.and_then(|mut file| {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }) {
        Ok(bytes) => bytes,
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => return MarkerRead::Missing,
        Err(source) => {
            return MarkerRead::Invalid(format!("cannot read {}: {source}", path.display()))
        }
    };
    let marker: RootMarker = match serde_json::from_slice(&bytes) {
        Ok(marker) => marker,
        Err(source) => {
            return MarkerRead::Invalid(format!("cannot parse {}: {source}", path.display()))
        }
    };
    if marker.schema != ROOT_SCHEMA && marker.schema != ADOPTED_ROOT_SCHEMA {
        return MarkerRead::Invalid(format!(
            "{} has unsupported root schema {}",
            path.display(),
            marker.schema
        ));
    }
    if crate::area::AreaKey::parse(&marker.area).is_err() || validate_label(&marker.label).is_err()
    {
        return MarkerRead::Invalid(format!("{} has an invalid area or label", path.display()));
    }
    if marker.schema == ROOT_SCHEMA && marker.folder.is_some() {
        return MarkerRead::Invalid(format!("{} has a folder in a v1 marker", path.display()));
    }
    if !valid_id(&marker.id) {
        return MarkerRead::Invalid(format!(
            "{} has an invalid root id {:?}",
            path.display(),
            marker.id
        ));
    }
    if marker.schema == ADOPTED_ROOT_SCHEMA
        && marker
            .folder
            .as_deref()
            .is_none_or(|folder| !valid_folder(folder))
    {
        return MarkerRead::Invalid(format!(
            "{} has an invalid recorded root folder",
            path.display()
        ));
    }
    MarkerRead::Valid(marker)
}

/// Publish a marker into a root folder by atomic rename.
pub(crate) fn write_marker(folder: &Path, marker: &RootMarker) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(marker)
        .map_err(|source| Error::unknown_state(format!("cannot encode a root marker: {source}")))?;
    publish(&folder.join(MARKER_NAME), &bytes)
}

/// The folder name of an owned root.
pub(crate) fn derived_folder(label: &str, id: &str) -> String {
    format!("{label}-{id}")
}

/// The hidden sibling folder a root with `id` is built in before publication.
pub(crate) fn creating_folder(id: &str) -> String {
    format!("{CREATING_PREFIX}{id}")
}

/// The root ID a creating folder name carries, when `name` is one.
pub(crate) fn creating_id(name: &str) -> Option<&str> {
    name.strip_prefix(CREATING_PREFIX)
        .filter(|id| !id.is_empty())
}

/// Whether a creating-prefixed folder carrying `marker` is a proven
/// half-created root: a Barge-created (v1) marker naming the ID in its own
/// name. The marker is the ownership proof — a name alone proves nothing,
/// so a sibling whose marker was never published (or is unreadable, or
/// belongs to another area) is not a leftover by this test and stays
/// reported like any other foreign folder.
pub(crate) fn is_creating_leftover(name: &str, marker: &RootMarker) -> bool {
    marker.schema == ROOT_SCHEMA && creating_id(name).is_some_and(|id| id == marker.id)
}

/// The schema name of a creating-intent record.
pub(crate) const CREATING_SCHEMA: &str = "barge.creating/1";

/// A record, published inside the area's `.barge/creating/` folder before
/// the creating sibling is made, that root creation for `id` has begun.
/// It is what proves ownership of a sibling whose marker was never
/// published: a crash in that window leaves the record behind, recoverable
/// by a later pass, while no record means Barge never began the sibling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CreatingRecord {
    pub schema: String,
    /// `<namespace>/<area>`.
    pub area: String,
    pub id: String,
    pub created_unix_ms: u64,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: crate::Extra,
}

/// The intent record `directory` holds for a root being created with `id`.
pub(crate) fn creating_record_path(directory: &Path, id: &str) -> PathBuf {
    directory
        .join(crate::area::BARGE_DIR)
        .join(crate::area::CREATING_DIR)
        .join(format!("{id}.json"))
}

/// Publish a creating-intent record by atomic rename.
pub(crate) fn write_creating_record(directory: &Path, record: &CreatingRecord) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(record).map_err(|source| {
        Error::unknown_state(format!("cannot encode a creating record: {source}"))
    })?;
    publish(&creating_record_path(directory, &record.id), &bytes)
}

/// Read the creating-intent record for `id`, when one was published.
pub(crate) fn read_creating_record(directory: &Path, id: &str) -> Option<CreatingRecord> {
    let bytes = fs::read(creating_record_path(directory, id)).ok()?;
    let record: CreatingRecord = serde_json::from_slice(&bytes).ok()?;
    (record.schema == CREATING_SCHEMA && record.id == id).then_some(record)
}

/// Whether `name` is the temporary file a marker publish writes beside the
/// marker (`state::publish` names it `.{marker}.<unique>.tmp`). Used only
/// to limit what an intent-proven sibling may hold, never as proof itself.
pub(crate) fn is_marker_temp(name: &str) -> bool {
    name.starts_with(&format!(".{MARKER_NAME}.")) && name.ends_with(".tmp")
}

/// Whether every entry in `path` is a regular marker temporary file: the
/// only contents a sibling can hold before its marker is published.
fn creating_contents_are_marker_temps(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    entries.flatten().all(|entry| {
        entry
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            && is_marker_temp(&entry.file_name().to_string_lossy())
    })
}

/// Whether the creating-prefixed folder `name` inside `directory` is a
/// proven half-created root of `area`: either its published v1 marker
/// proves it, or no marker was published but the creating-intent record
/// for the ID in its name does — and it holds nothing but marker
/// temporaries. Anything else is not Barge's to suppress or reap.
pub(crate) fn proven_creating_leftover(
    directory: &Path,
    name: &str,
    marker: &MarkerRead,
    area: &str,
) -> bool {
    match marker {
        MarkerRead::Valid(marker) => marker.area == area && is_creating_leftover(name, marker),
        MarkerRead::Missing => {
            let Some(id) = creating_id(name) else {
                return false;
            };
            read_creating_record(directory, id).is_some_and(|record| record.area == area)
                && creating_contents_are_marker_temps(&directory.join(name))
        }
        MarkerRead::Invalid(_) => false,
    }
}

/// Validate a label a consumer supplies for a root.
pub(crate) fn validate_label(label: &str) -> Result<()> {
    let mut bytes = label.bytes();
    let first = bytes.next();
    let valid_first = first.is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit());
    let valid_rest =
        bytes.all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if !valid_first || !valid_rest || label.len() > MAX_LABEL || label.ends_with('-') {
        return Err(Error::usage(format!(
            "root label {label:?} must be 1-{MAX_LABEL} characters of lowercase letters, digits or '-', not ending in '-'"
        )));
    }
    Ok(())
}

/// Validate a root ID.
pub(crate) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        && id
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphanumeric())
}

/// Validate a root ID, naming the field on failure.
pub(crate) fn validate_id(id: &str) -> Result<()> {
    if valid_id(id) {
        Ok(())
    } else {
        Err(Error::usage(format!(
            "root id {id:?} must be a 1-{MAX_ID} character plain token of letters, digits, '-' or '_'",
        )))
    }
}

/// Whether `folder` is one plain directory name.
pub(crate) fn valid_folder(folder: &str) -> bool {
    !folder.is_empty()
        && folder != "."
        && folder != ".."
        && !folder.contains(['/', '\\', '\0'])
        && !folder.chars().any(char::is_control)
}

/// The directory recorded by a marker, or the legacy derived name.
pub(crate) fn marker_folder(marker: &RootMarker) -> String {
    marker
        .folder
        .clone()
        .unwrap_or_else(|| derived_folder(&marker.label, &marker.id))
}

/// Mint a new root ID from the operating system's random source.
pub(crate) fn mint_id() -> Result<String> {
    let mut bytes = [0_u8; MINT_ID_BYTES];
    let mut source = File::open("/dev/urandom").map_err(|source| {
        Error::io(
            "cannot open the random source",
            Path::new("/dev/urandom"),
            &source,
        )
    })?;
    source.read_exact(&mut bytes).map_err(|source| {
        Error::io(
            "cannot read the random source",
            Path::new("/dev/urandom"),
            &source,
        )
    })?;
    let mut id = String::with_capacity(MINT_ID_BYTES * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in bytes {
        id.push(char::from(HEX[usize::from(byte >> 4)]));
        id.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    Ok(id)
}

/// The bytes a folder holds, without following symlinks or crossing into
/// another filesystem. Any part of the tree the walk could not see is reported
/// as an approximate size rather than silently counted as nothing.
pub(crate) fn tree_bytes(path: &Path) -> TreeSize {
    #[cfg(test)]
    TREE_BYTES_CALLS.with(|calls| calls.set(calls.get() + 1));
    crate::os::measure_tree(path)
}

#[cfg(test)]
thread_local! {
    static TREE_BYTES_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_tree_bytes_calls() {
    TREE_BYTES_CALLS.with(|calls| calls.set(0));
}

#[cfg(test)]
pub(crate) fn tree_bytes_calls() -> usize {
    TREE_BYTES_CALLS.with(std::cell::Cell::get)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// The bytes a file is charged for, as a measured tree counts them.
    fn allocated(path: &Path) -> u64 {
        fs::symlink_metadata(path).unwrap().blocks() * 512
    }

    /// Restores a folder's mode so the fixture can still remove it.
    struct ModeGuard(PathBuf);

    impl Drop for ModeGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
        }
    }

    fn folder(label: &str) -> (crate::testing::TempDir, PathBuf) {
        let temp = crate::testing::TempDir::new(label).unwrap();
        let root = temp.path().join("slot-0123456789abcdef");
        fs::create_dir(&root).unwrap();
        (temp, root)
    }

    #[test]
    fn validators_check_root_components() {
        for value in ["", "-a", "a-", "A", "a/b"] {
            assert!(validate_label(value).is_err(), "{value:?}");
        }
        assert!(validate_label("a-1").is_ok());
        for value in ["", "-a", "a/b", "a.b"] {
            assert!(!valid_id(value), "{value:?}");
        }
        assert!(valid_id("A_1-2"));
        for value in ["", ".", "..", "a/b", "a\\b", "a\n"] {
            assert!(!valid_folder(value), "{value:?}");
        }
        assert!(valid_folder("a folder"));
    }

    #[test]
    fn invalid_marker_fields_are_rejected() {
        let (_tmp, path) = folder("marker-validation");
        let marker = RootMarker {
            schema: ROOT_SCHEMA.to_string(),
            area: "test/area".into(),
            id: "abc".into(),
            label: "root".into(),
            created_unix_ms: 0,
            expires_unix_ms: None,
            folder: None,
            extra: crate::Extra::new(),
        };
        for field in 0..4 {
            let mut invalid = marker.clone();
            match field {
                0 => invalid.area = "bad".into(),
                1 => invalid.label = "Bad".into(),
                2 => invalid.folder = Some("folder".into()),
                _ => invalid.schema = "barge.root/99".into(),
            }
            write_marker(&path, &invalid).unwrap();
            assert!(matches!(read_marker(&path), MarkerRead::Invalid(_)));
        }
        let mut adopted = marker;
        adopted.schema = ADOPTED_ROOT_SCHEMA.into();
        adopted.folder = Some("folder".into());
        write_marker(&path, &adopted).unwrap();
        assert!(matches!(read_marker(&path), MarkerRead::Valid(_)));
    }

    #[test]
    fn an_unreadable_entry_makes_the_size_approximate() {
        if crate::os::running_as_root() {
            return; // Root reads a 0o000 folder, so the mode denies nothing.
        }
        let (_temp, root) = folder("root-unreadable");
        fs::write(root.join("readable.bin"), vec![b'x'; 6]).unwrap();
        let hidden = root.join("hidden");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("unread.bin"), vec![b'x'; 16]).unwrap();
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
        let _guard = ModeGuard(hidden);

        let size = tree_bytes(&root);
        assert_eq!(
            size.bytes,
            allocated(&root.join("readable.bin")),
            "the readable file is still counted"
        );
        assert!(size.approximate, "an unreadable entry is never zero");
    }
}
