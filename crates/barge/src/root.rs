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

/// The schema name of a creating sibling's ownership file.
pub(crate) const CREATING_SCHEMA: &str = "barge.creating/1";

/// The ownership file a creating sibling holds as its first content,
/// written immediately after Barge makes the sibling folder and removed
/// again once the root marker exists. It is what proves ownership of a
/// sibling whose marker was never published. A folder Barge did not make
/// never receives one: the file is written only inside a sibling this
/// creation just made, so its presence — like the marker's — is proof,
/// and its absence means nothing is proven.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CreatingOwnership {
    pub schema: String,
    /// `<namespace>/<area>`.
    pub area: String,
    pub id: String,
    pub created_unix_ms: u64,
    /// Fields this build does not know, kept so a write puts them back.
    #[serde(default, flatten, skip_serializing_if = "crate::extra::is_empty")]
    pub extra: crate::Extra,
}

/// The ownership file name inside a creating sibling.
pub(crate) const CREATING_NAME: &str = ".barge-creating.json";

/// Publish the ownership file into a just-made creating sibling.
pub(crate) fn write_creating_ownership(folder: &Path, ownership: &CreatingOwnership) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(ownership).map_err(|source| {
        Error::unknown_state(format!("cannot encode a creating ownership file: {source}"))
    })?;
    publish(&folder.join(CREATING_NAME), &bytes)
}

/// Parse ownership bytes, when they are a complete record for `id`.
fn parse_creating_ownership(bytes: &[u8], id: &str) -> Option<CreatingOwnership> {
    let ownership: CreatingOwnership = serde_json::from_slice(bytes).ok()?;
    (ownership.schema == CREATING_SCHEMA && ownership.id == id).then_some(ownership)
}

/// Read a proof file's bytes through an open descriptor, when it opened
/// as a regular file. The open never follows a symlink and never blocks
/// on a special file, whatever sits at the path.
fn read_opened(file: std::io::Result<File>) -> Option<Vec<u8>> {
    use std::io::Read as _;

    let mut file = file.ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// Read the ownership proof in a creating sibling, when it holds a valid
/// one for `id`: the ownership file itself, or — when a crash stopped its
/// publish after the temporary file was completely written but before it
/// was renamed into place — that temporary file. Recovery is by content,
/// never by name alone: a temporary counts only when its bytes parse as a
/// complete ownership record for this ID, so an incomplete write proves
/// nothing. A present-but-invalid ownership file is never skipped over.
/// Every candidate is opened as a regular file without following links,
/// so a special file at a proof name can neither block nor prove.
pub(crate) fn read_creating_ownership(folder: &Path, id: &str) -> Option<CreatingOwnership> {
    let final_path = folder.join(CREATING_NAME);
    if fs::symlink_metadata(&final_path).is_ok() {
        let bytes = read_opened(crate::os::open_regular_nofollow(&final_path))?;
        return parse_creating_ownership(&bytes, id);
    }
    let mut temps: Vec<PathBuf> = fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| is_temp_of(name, CREATING_NAME))
        })
        .collect();
    temps.sort();
    temps.into_iter().find_map(|path| {
        read_opened(crate::os::open_regular_nofollow(&path))
            .and_then(|bytes| parse_creating_ownership(&bytes, id))
    })
}

/// Read the ownership proof through an already-open sibling folder, for
/// revalidation: names come from listing the folder, but every candidate
/// is opened relative to the opened descriptor, without following links.
pub(crate) fn read_creating_ownership_in(
    directory: &File,
    folder: &Path,
    id: &str,
) -> Option<CreatingOwnership> {
    match crate::os::open_marker_at(directory, CREATING_NAME) {
        Ok(file) => {
            return read_opened(Ok(file)).and_then(|bytes| parse_creating_ownership(&bytes, id));
        }
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return None,
    }
    let mut temps: Vec<String> = fs::read_dir(folder)
        .ok()?
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_temp_of(name, CREATING_NAME))
        .collect();
    temps.sort();
    temps.into_iter().find_map(|name| {
        read_opened(crate::os::open_marker_at(directory, &name))
            .and_then(|bytes| parse_creating_ownership(&bytes, id))
    })
}

/// Whether `name` is the temporary file a publish writes beside `base`
/// (`state::publish` names it `.{base}.<unique>.tmp`). Used only to limit
/// what a proven sibling may hold, never as proof itself.
fn is_temp_of(name: &str, base: &str) -> bool {
    name.starts_with(&format!(".{base}.")) && name.ends_with(".tmp")
}

/// Whether `name` is a temporary file of the marker or ownership publish.
fn is_creating_temp(name: &str) -> bool {
    is_temp_of(name, MARKER_NAME) || is_temp_of(name, CREATING_NAME)
}

/// Whether every entry in `path` is the ownership file or a temporary file
/// of the two publishes a sibling undergoes before its marker exists: the
/// only contents a sibling can hold before its marker is published.
fn creating_contents_are_barges(path: &Path) -> bool {
    let Ok(entries) = fs::read_dir(path) else {
        return false;
    };
    entries.flatten().all(|entry| {
        let raw_name = entry.file_name();
        let name = raw_name.to_string_lossy();
        entry
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && !metadata.file_type().is_symlink())
            && (name == CREATING_NAME || is_creating_temp(&name))
    })
}

/// Whether the creating-prefixed folder `name` inside `directory` is a
/// proven half-created root of `area`: either its published v1 marker
/// proves it, or no marker was published but the ownership file written
/// as the sibling's first content does — and it holds nothing beyond
/// Barge's own publish files. Anything else (including the empty folder
/// a crash in the instant after creation leaves, before the ownership
/// file could be written) is not Barge's to suppress or reap.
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
            let sibling = directory.join(name);
            read_creating_ownership(&sibling, id).is_some_and(|own| own.area == area)
                && creating_contents_are_barges(&sibling)
        }
        MarkerRead::Invalid(_) => false,
    }
}

/// Whether an opened creating sibling is still a proven half-created root
/// of `area`, reading its ownership proof through the opened descriptor.
/// The caller has already established the opened folder's identity; this
/// is the same proof test as [`proven_creating_leftover`] over that folder.
pub(crate) fn proven_creating_leftover_in(
    opened: &File,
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
            let sibling = directory.join(name);
            read_creating_ownership_in(opened, &sibling, id).is_some_and(|own| own.area == area)
                && creating_contents_are_barges(&sibling)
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

/// Measure a root's size the way Barge counts it.
///
/// A caller that measures a root to pass to
/// [`Hold::release`](crate::hold::Hold::release) should measure it with this
/// function, under the same hold, so its number means what Barge's own does.
///
/// What counts:
///
/// - Every entry that is not a folder or a symlink counts its allocated
///   512-byte blocks (`st_blocks * 512`), not its apparent length, so a sparse
///   file counts what it occupies. A plain file at `path` counts the same way.
/// - A folder adds nothing itself; only what it contains is counted.
/// - Hard links are not de-duplicated: each name in the tree counts its
///   inode's allocated bytes, so a file linked twice counts twice.
/// - Barge's own marker, `.barge-root.json`, sits in the root and counts like
///   any other file.
/// - Symlinks are never followed, and a symlink counts nothing.
/// - A nested mount (another filesystem) is not entered and is not counted. That
///   is not an approximation: its bytes are not the root's.
///
/// What makes the result approximate, which sets `approximate` and leaves
/// `bytes` a lower bound: an entry that cannot be read, a folder that cannot be
/// listed or opened, a tree more than 128 folders deep, a missing `path`, or a
/// `path` that is a symlink.
///
/// The same walk backs deletion, so a size never counts a tree the deletion
/// would refuse to reach.
pub fn tree_bytes(path: &Path) -> TreeSize {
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
