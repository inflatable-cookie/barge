//! Safe tar parser, validator and extractor for tree archive run sources.
//!
//! Only plain regular files, directories, symlinks and PAX/GNU name headers are
//! accepted. Every path is validated to remain strictly inside the work tree
//! (no absolute paths, no `.` or `..` components, no `.git` entries, no
//! traversal through symlinks, and no symlinks whose target escapes the tree
//! directly or through a symlink chain).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::ops::Range;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::{Error, Result};

const BLOCK_SIZE: usize = 512;
const MAX_SYMLINK_HOPS: usize = 40;
// Legacy JSON could never carry an extension header this large. Keep the
// file-backed parser from allocating an expanded archive as header metadata.
const MAX_EXTENDED_HEADER_BYTES: usize = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    File,
    Directory,
    Symlink,
}

struct ParsedEntry {
    path: String,
    parts: Vec<String>,
    kind: EntryKind,
    mode: u32,
    data: Range<u64>,
    linkname: String,
}

#[derive(Default)]
struct PendingOverrides {
    path: Option<String>,
    linkpath: Option<String>,
    size: Option<usize>,
}

impl PendingOverrides {
    fn is_empty(&self) -> bool {
        self.path.is_none() && self.linkpath.is_none() && self.size.is_none()
    }
}

/// Old clients send a tar in JSON. Binary uploads stage the expanded tar on
/// the run volume, so archive size need not translate into memory use.
#[derive(Debug)]
pub(crate) enum ArchiveBody {
    Memory(Vec<u8>),
    File(File),
}

impl ArchiveBody {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::Memory(bytes) => parse_and_validate(&mut Cursor::new(bytes))?,
            Self::File(file) => parse_and_validate(&mut &*file)?,
        };
        Ok(())
    }

    pub(crate) fn unpack(&self, dest: &Path) -> Result<()> {
        match self {
            Self::Memory(bytes) => unpack_archive(&mut Cursor::new(bytes), dest),
            Self::File(file) => unpack_archive(&mut &*file, dest),
        }
    }
}

/// Validate before extracting, and never follow a symlink outside `dest`.
fn unpack_archive(tar: &mut (impl Read + Seek), dest: &Path) -> Result<()> {
    let entries = parse_and_validate(tar)?;
    for entry in entries {
        match entry.kind {
            EntryKind::Directory => {
                let _ = ensure_dir_no_follow(dest, &entry.parts)?;
            }
            EntryKind::File => {
                let (name, parent_parts) = entry
                    .parts
                    .split_last()
                    .ok_or_else(|| Error::new("archive entry path is empty"))?;
                let parent = ensure_dir_no_follow(dest, parent_parts)?;
                let path = parent.join(name);
                let mut file = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&path)
                    .map_err(|error| {
                        Error::new(format!(
                            "cannot create archive file {}: {error}",
                            entry.path
                        ))
                    })?;
                tar.seek(SeekFrom::Start(entry.data.start))
                    .map_err(tar_io)?;
                let size = entry.data.end - entry.data.start;
                let written = io::copy(&mut tar.take(size), &mut file).map_err(|error| {
                    Error::new(format!("cannot write archive file {}: {error}", entry.path))
                })?;
                if written != size {
                    return Err(Error::new("archive entry ended before its declared size"));
                }
                let file_mode = if entry.mode & 0o111 != 0 {
                    0o755
                } else {
                    0o644
                };
                fs::set_permissions(&path, fs::Permissions::from_mode(file_mode)).map_err(
                    |error| {
                        Error::new(format!("cannot set permissions on {}: {error}", entry.path))
                    },
                )?;
            }
            EntryKind::Symlink => {
                let (name, parent_parts) = entry
                    .parts
                    .split_last()
                    .ok_or_else(|| Error::new("archive symlink path is empty"))?;
                let parent = ensure_dir_no_follow(dest, parent_parts)?;
                let path = parent.join(name);
                if fs::symlink_metadata(&path).is_ok() {
                    return Err(Error::new(format!(
                        "archive contains duplicate entry {:?}",
                        entry.path
                    )));
                }
                std::os::unix::fs::symlink(&entry.linkname, &path).map_err(|error| {
                    Error::new(format!(
                        "cannot create archive symlink {}: {error}",
                        entry.path
                    ))
                })?;
            }
        }
    }
    Ok(())
}

fn ensure_dir_no_follow(root: &Path, parts: &[String]) -> Result<PathBuf> {
    let mut current = root.to_path_buf();
    for part in parts {
        current.push(part);
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                if !meta.is_dir() {
                    return Err(Error::new(format!(
                        "archive path component {} is not a directory",
                        current.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current).map_err(|err| {
                    Error::new(format!(
                        "cannot create archive directory {}: {err}",
                        current.display()
                    ))
                })?;
                fs::set_permissions(&current, fs::Permissions::from_mode(0o755)).map_err(
                    |err| {
                        Error::new(format!(
                            "cannot set permissions on directory {}: {err}",
                            current.display()
                        ))
                    },
                )?;
            }
            Err(error) => {
                return Err(Error::new(format!(
                    "cannot inspect archive directory {}: {error}",
                    current.display()
                )));
            }
        }
    }
    Ok(current)
}

fn parse_and_validate(tar: &mut (impl Read + Seek)) -> Result<Vec<ParsedEntry>> {
    let length = tar.seek(SeekFrom::End(0)).map_err(tar_io)?;
    if length == 0 || !length.is_multiple_of(BLOCK_SIZE as u64) {
        return Err(Error::new(
            "invalid tar archive: size must be a non-empty multiple of 512 bytes",
        ));
    }
    tar.rewind().map_err(tar_io)?;
    let mut offset = 0;
    let mut pending = PendingOverrides::default();
    let mut saw_end = false;
    let mut entries = Vec::new();
    let mut symlinks: HashMap<String, String> = HashMap::new();
    let mut files: HashSet<String> = HashSet::new();
    let mut dirs: HashSet<String> = HashSet::new();
    let mut header = [0; BLOCK_SIZE];

    while offset < length {
        tar.read_exact(&mut header).map_err(tar_io)?;
        offset += BLOCK_SIZE as u64;

        if header.iter().all(|&b| b == 0) {
            if !pending.is_empty() {
                return Err(Error::new(
                    "invalid tar archive: dangling extended header before end of archive",
                ));
            }
            verify_zero_padding(tar)?;
            saw_end = true;
            break;
        }

        verify_checksum(&header)?;
        let header_size = parse_size(&header[124..136])?;
        let size = pending.size.take().unwrap_or(header_size);
        let padded_size = size
            .checked_next_multiple_of(BLOCK_SIZE)
            .ok_or_else(|| Error::new("invalid tar archive: entry size overflow"))?;
        let end = offset
            .checked_add(padded_size as u64)
            .filter(|&end| end <= length)
            .ok_or_else(|| {
                Error::new("invalid tar archive: entry payload extends past end of archive")
            })?;
        let data = offset..offset + size as u64;
        offset = end;

        let typeflag = header[156];
        if matches!(typeflag, b'x' | b'g' | b'L' | b'K') {
            if size > MAX_EXTENDED_HEADER_BYTES {
                return Err(Error::new("tar extension header is too large"));
            }
            let mut extended = vec![0; size];
            tar.read_exact(&mut extended).map_err(tar_io)?;
            match typeflag {
                b'x' => parse_pax_records(&extended, &mut pending)?,
                b'g' => parse_pax_records(&extended, &mut PendingOverrides::default())?,
                b'L' => pending.path = Some(decode_long_string(&extended, "long path")?),
                _ => pending.linkpath = Some(decode_long_string(&extended, "long linkpath")?),
            }
            tar.seek(SeekFrom::Start(end)).map_err(tar_io)?;
            continue;
        }
        tar.seek(SeekFrom::Start(end)).map_err(tar_io)?;

        let kind = match typeflag {
            b'0' | b'\0' => EntryKind::File,
            b'2' => EntryKind::Symlink,
            b'5' => EntryKind::Directory,
            other => {
                return Err(Error::new(format!(
                    "unsupported tar entry type {:?}",
                    other as char
                )));
            }
        };
        let mode = parse_octal_u32(&header[100..108]).unwrap_or(0o644);
        let raw_path = match pending.path.take() {
            Some(path) => path,
            None => header_path(&header)?,
        };
        let raw_linkname = match pending.linkpath.take() {
            Some(link) => link,
            None => c_string(&header[157..257], "linkname")?,
        };

        let parts = validate_entry_path(&raw_path, kind == EntryKind::Directory)?;
        let normalized = parts.join("/");
        if symlinks.contains_key(&normalized)
            || files.contains(&normalized)
            || (kind != EntryKind::Directory && dirs.contains(&normalized))
        {
            return Err(Error::new(format!(
                "archive contains conflicting or duplicate entry {normalized:?}"
            )));
        }

        match kind {
            EntryKind::File => {
                files.insert(normalized.clone());
            }
            EntryKind::Directory => {
                dirs.insert(normalized.clone());
            }
            EntryKind::Symlink => {
                validate_symlink_syntax(&normalized, parts.len() - 1, &raw_linkname)?;
                symlinks.insert(normalized.clone(), raw_linkname.clone());
            }
        }

        entries.push(ParsedEntry {
            path: normalized,
            parts,
            kind,
            mode,
            data,
            linkname: raw_linkname,
        });
    }

    if !saw_end {
        return Err(Error::new(
            "invalid tar archive: missing end-of-archive marker",
        ));
    }

    for entry in &entries {
        let mut prefix = String::new();
        for part in &entry.parts[..entry.parts.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            if symlinks.contains_key(&prefix) {
                return Err(Error::new(format!(
                    "archive entry {:?} traverses symlink {:?}",
                    entry.path, prefix
                )));
            }
            if files.contains(&prefix) {
                return Err(Error::new(format!(
                    "archive entry {:?} treats file {:?} as a directory",
                    entry.path, prefix
                )));
            }
        }
    }

    for (link_path, target) in &symlinks {
        validate_symlink_chain(link_path, target, &symlinks)?;
    }

    Ok(entries)
}

fn verify_zero_padding(tar: &mut impl Read) -> Result<()> {
    let mut buffer = [0; 4096];
    loop {
        let count = tar.read(&mut buffer).map_err(tar_io)?;
        if count == 0 {
            return Ok(());
        }
        if buffer[..count].iter().any(|&byte| byte != 0) {
            return Err(Error::new(
                "invalid tar archive: unexpected data after end-of-archive marker",
            ));
        }
    }
}

fn tar_io(error: io::Error) -> Error {
    Error::new(format!("cannot read tar archive: {error}"))
}

fn verify_checksum(header: &[u8]) -> Result<()> {
    let expected = parse_octal_u32(&header[148..156])
        .ok_or_else(|| Error::new("invalid tar header checksum"))?;
    let mut sum = 0_u32;
    for (idx, &byte) in header.iter().enumerate() {
        let value = if (148..156).contains(&idx) {
            b' '
        } else {
            byte
        };
        sum += u32::from(value);
    }
    if sum != expected {
        return Err(Error::new("tar header checksum mismatch"));
    }
    Ok(())
}

fn parse_octal_u32(field: &[u8]) -> Option<u32> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end]).ok()?.trim();
    if text.is_empty() {
        return Some(0);
    }
    u32::from_str_radix(text, 8).ok()
}

fn parse_size(field: &[u8]) -> Result<usize> {
    if field[0] & 0x80 != 0 {
        let mut val = u128::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = (val << 8) | u128::from(b);
        }
        return usize::try_from(val)
            .map_err(|_| Error::new("tar entry size exceeds supported range"));
    }
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let text = std::str::from_utf8(&field[..end])
        .map_err(|_| Error::new("tar entry size is not valid UTF-8"))?
        .trim();
    if text.is_empty() {
        return Ok(0);
    }
    usize::from_str_radix(text, 8)
        .map_err(|_| Error::new(format!("invalid tar entry size {text:?}")))
}

fn c_string(field: &[u8], label: &str) -> Result<String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    std::str::from_utf8(&field[..end])
        .map(str::to_owned)
        .map_err(|_| Error::new(format!("tar {label} is not valid UTF-8")))
}

fn decode_long_string(data: &[u8], label: &str) -> Result<String> {
    let trimmed = data.strip_suffix(&[0]).unwrap_or(data);
    if trimmed.contains(&0) {
        return Err(Error::new(format!("tar {label} contains a NUL byte")));
    }
    std::str::from_utf8(trimmed)
        .map(str::to_owned)
        .map_err(|_| Error::new(format!("tar {label} is not valid UTF-8")))
}

fn header_path(header: &[u8]) -> Result<String> {
    let name = c_string(&header[0..100], "entry name")?;
    let magic = &header[257..263];
    let prefix = if magic == b"ustar\0" || magic == b"ustar " {
        c_string(&header[345..500], "entry prefix")?
    } else {
        String::new()
    };
    if prefix.is_empty() {
        Ok(name)
    } else if name.is_empty() {
        Ok(prefix)
    } else {
        Ok(format!("{prefix}/{name}"))
    }
}

fn parse_pax_records(data: &[u8], overrides: &mut PendingOverrides) -> Result<()> {
    let mut cursor = 0usize;
    while cursor < data.len() {
        let rest = &data[cursor..];
        let space = rest
            .iter()
            .position(|&b| b == b' ')
            .ok_or_else(|| Error::new("malformed PAX extended header record"))?;
        let len_str = std::str::from_utf8(&rest[..space])
            .map_err(|_| Error::new("PAX record length is not valid UTF-8"))?;
        let record_len: usize = len_str
            .parse()
            .map_err(|_| Error::new("invalid PAX record length"))?;
        if record_len < space + 2 || record_len > rest.len() {
            return Err(Error::new("PAX record length out of bounds"));
        }
        let record = &rest[space + 1..record_len];
        let line = record
            .strip_suffix(b"\n")
            .ok_or_else(|| Error::new("PAX record missing trailing newline"))?;
        let eq = line
            .iter()
            .position(|&b| b == b'=')
            .ok_or_else(|| Error::new("PAX record missing '='"))?;
        let key = std::str::from_utf8(&line[..eq])
            .map_err(|_| Error::new("PAX record key is not valid UTF-8"))?;
        let value = std::str::from_utf8(&line[eq + 1..])
            .map_err(|_| Error::new("PAX record value is not valid UTF-8"))?;
        match key {
            "path" => overrides.path = Some(value.to_owned()),
            "linkpath" => overrides.linkpath = Some(value.to_owned()),
            "size" => {
                let size: usize = value
                    .parse()
                    .map_err(|_| Error::new("invalid PAX size value"))?;
                overrides.size = Some(size);
            }
            _ => {}
        }
        cursor = cursor
            .checked_add(record_len)
            .ok_or_else(|| Error::new("PAX record length overflow"))?;
    }
    Ok(())
}

fn validate_entry_path(raw: &str, is_dir: bool) -> Result<Vec<String>> {
    if raw.contains('\0') {
        return Err(Error::new(format!("archive path {raw:?} contains NUL")));
    }
    if raw.starts_with('/') {
        return Err(Error::new(format!(
            "archive path {raw:?} must not be absolute"
        )));
    }
    let trimmed = if is_dir {
        raw.strip_suffix('/').unwrap_or(raw)
    } else {
        raw
    };
    if trimmed.is_empty() {
        return Err(Error::new("archive entry path must not be empty"));
    }
    let mut parts = Vec::new();
    for part in trimmed.split('/') {
        if part.is_empty() || part == "." || part == ".." || part == ".git" {
            return Err(Error::new(format!(
                "archive path {raw:?} contains forbidden component {part:?}"
            )));
        }
        parts.push(part.to_owned());
    }
    Ok(parts)
}

fn validate_symlink_syntax(path: &str, parent_depth: usize, target: &str) -> Result<()> {
    if target.is_empty() || target.contains('\0') {
        return Err(Error::new(format!(
            "archive symlink {path:?} has an invalid target"
        )));
    }
    if target.starts_with('/') {
        return Err(Error::new(format!(
            "archive symlink {path:?} -> {target:?} must not be absolute"
        )));
    }
    let mut depth = parent_depth;
    for part in target.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                depth = depth.checked_sub(1).ok_or_else(|| {
                    Error::new(format!(
                        "archive symlink {path:?} -> {target:?} escapes the work tree"
                    ))
                })?;
            }
            _ => depth += 1,
        }
    }
    Ok(())
}

fn validate_symlink_chain(
    link_path: &str,
    target: &str,
    symlinks: &HashMap<String, String>,
) -> Result<()> {
    let mut current: Vec<String> = link_path
        .rsplit_once('/')
        .map(|(parent, _)| parent.split('/').map(str::to_owned).collect())
        .unwrap_or_default();
    let mut remaining: VecDeque<String> = target.split('/').map(str::to_owned).collect();
    let mut hops = 0usize;

    while let Some(part) = remaining.pop_front() {
        match part.as_str() {
            "" | "." => {}
            ".." => {
                if current.pop().is_none() {
                    return Err(Error::new(format!(
                        "archive symlink {link_path:?} -> {target:?} escapes the work tree"
                    )));
                }
            }
            _ => {
                current.push(part);
                let candidate = current.join("/");
                if let Some(next_target) = symlinks.get(&candidate) {
                    hops += 1;
                    if hops > MAX_SYMLINK_HOPS {
                        return Err(Error::new(format!(
                            "archive symlink {link_path:?} exceeds maximum symlink depth"
                        )));
                    }
                    if next_target.starts_with('/') {
                        return Err(Error::new(format!(
                            "archive symlink {link_path:?} escapes the work tree"
                        )));
                    }
                    current.pop();
                    for segment in next_target.split('/').rev() {
                        remaining.push_front(segment.to_owned());
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn tar_entry(
        path: &str,
        typeflag: u8,
        mode: u32,
        linkname: &str,
        data: &[u8],
    ) -> Vec<u8> {
        let mut header = [0_u8; BLOCK_SIZE];
        assert!(path.len() <= 100);
        assert!(linkname.len() <= 100);
        header[..path.len()].copy_from_slice(path.as_bytes());
        let mode_str = format!("{mode:07o}\0");
        header[100..108].copy_from_slice(mode_str.as_bytes());
        let uid_gid = b"0000000\0";
        header[108..116].copy_from_slice(uid_gid);
        header[116..124].copy_from_slice(uid_gid);
        let size = if matches!(typeflag, b'0' | b'\0' | b'x' | b'g' | b'L' | b'K') {
            data.len()
        } else {
            0
        };
        let size_str = format!("{size:011o}\0");
        header[124..136].copy_from_slice(size_str.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].fill(b' ');
        header[156] = typeflag;
        header[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let sum_str = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(sum_str.as_bytes());

        let mut out = header.to_vec();
        if size > 0 {
            out.extend_from_slice(data);
            let rem = size % BLOCK_SIZE;
            if rem != 0 {
                out.resize(out.len() + (BLOCK_SIZE - rem), 0);
            }
        }
        out
    }

    pub(super) fn finish_tar(mut bytes: Vec<u8>) -> Vec<u8> {
        bytes.resize(bytes.len() + BLOCK_SIZE * 2, 0);
        bytes
    }

    #[test]
    fn refuses_parent_absolute_dotgit_and_symlink_escapes() {
        let bad_cases = [
            tar_entry("../escape.txt", b'0', 0o644, "", b"bad"),
            tar_entry("sub/../../escape.txt", b'0', 0o644, "", b"bad"),
            tar_entry("/etc/passwd", b'0', 0o644, "", b"bad"),
            tar_entry(".git/config", b'0', 0o644, "", b"bad"),
            tar_entry("link", b'2', 0o777, "/etc/passwd", b""),
            tar_entry("link", b'2', 0o777, "../secret", b""),
            tar_entry("sub/link", b'2', 0o777, "../../secret", b""),
            {
                let mut chained = tar_entry("other", b'2', 0o777, "a/link/..", b"");
                chained.extend(tar_entry("a/link", b'2', 0o777, "..", b""));
                chained
            },
            {
                let mut traverse = tar_entry("sub", b'2', 0o777, "real", b"");
                traverse.extend(tar_entry("sub/file.txt", b'0', 0o644, "", b"bad"));
                traverse
            },
        ];
        for bytes in bad_cases {
            let tar = finish_tar(bytes);
            assert!(parse_and_validate(&mut Cursor::new(&tar)).is_err());
            let dir = tempfile_dir("bad-tar");
            assert!(unpack_archive(&mut Cursor::new(&tar), dir.path()).is_err());
        }
    }

    fn tempfile_dir(name: &str) -> barge::testing::TempDir {
        barge::testing::TempDir::new(name).unwrap()
    }

    fn sign_header(header: &mut [u8; BLOCK_SIZE]) {
        header[148..156].fill(b' ');
        let sum: u32 = header.iter().map(|&b| u32::from(b)).sum();
        let sum_str = format!("{sum:06o}\0 ");
        header[148..156].copy_from_slice(sum_str.as_bytes());
    }

    #[test]
    fn refuses_oversized_base256_entry_size_without_panicking() {
        for raw_size in [u64::MAX - 511, u64::MAX] {
            let mut header = [0_u8; BLOCK_SIZE];
            header[..8].copy_from_slice(b"huge.bin");
            header[100..108].copy_from_slice(b"0000644\0");
            header[108..116].copy_from_slice(b"0000000\0");
            header[116..124].copy_from_slice(b"0000000\0");
            header[124] = 0x80;
            header[128..136].copy_from_slice(&raw_size.to_be_bytes());
            header[136..148].copy_from_slice(b"00000000000\0");
            header[156] = b'0';
            header[257..263].copy_from_slice(b"ustar\0");
            header[263..265].copy_from_slice(b"00");
            sign_header(&mut header);

            let tar = finish_tar(header.to_vec());
            assert!(
                parse_and_validate(&mut Cursor::new(&tar)).is_err(),
                "{raw_size:#x}"
            );
            let dir = tempfile_dir("huge-base256");
            assert!(
                unpack_archive(&mut Cursor::new(&tar), dir.path()).is_err(),
                "{raw_size:#x}"
            );
        }
    }

    #[test]
    fn refuses_oversized_pax_record_length_without_panicking() {
        for record in [
            format!("{} path=a\n", usize::MAX),
            format!("6 a=b\n{} path=a\n", usize::MAX - 5),
            "999999 path=a\n".to_string(),
        ] {
            let mut pax = tar_entry("pax", b'x', 0o644, "", record.as_bytes());
            pax.extend(tar_entry("a.txt", b'0', 0o644, "", b"ok"));
            let tar = finish_tar(pax);
            assert!(
                parse_and_validate(&mut Cursor::new(&tar)).is_err(),
                "{record:?}"
            );
            let dir = tempfile_dir("huge-pax");
            assert!(
                unpack_archive(&mut Cursor::new(&tar), dir.path()).is_err(),
                "{record:?}"
            );
        }
    }
}
