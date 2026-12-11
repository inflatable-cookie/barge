//! Attach and detach only disk-image devices reported by macOS as RAM.
//!
//! A new volume is formatted with `newfs_apfs` as the calling user, mounted,
//! given an FSEvents opt-out, then remounted with ownership enforced before
//! Barge marks it. File ownership and modes then apply, as on any other local
//! volume. `diskutil eraseVolume` cannot do this: it formats through the
//! disk-arbitration daemon, so the volume root belongs to root and an
//! owners-enforced mount is unusable without a root `chown`.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::{Error, Result};

const HDIUTIL: &str = "/usr/bin/hdiutil";
const DISKUTIL: &str = "/usr/sbin/diskutil";
const NEWFS_APFS: &str = "/sbin/newfs_apfs";

pub(in crate::os) fn create(mount: &Path, size: u64, id: &str) -> Result<()> {
    if mount.parent() != Some(Path::new("/Volumes")) {
        return Err(Error::usage("managed RAM disks mount under /Volumes"));
    }
    let label = mount
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| Error::usage("invalid managed RAM disk name"))?;
    let image = format!("ram://{}", size.div_ceil(512));
    let attached = command(HDIUTIL, &["attach", "-nomount", &image])?;
    let device = String::from_utf8_lossy(&attached);
    let device = device.trim();
    if !is_whole_disk(device) {
        return Err(Error::unknown_state(
            "hdiutil did not report a single whole disk for the RAM image",
        ));
    }

    let initialize = || {
        // Format as the calling user so the volume root belongs to them:
        // `newfs_apfs` defaults `-U`/`-G` to the current UID/GID. A disk-image
        // volume still mounts `noowners`, which ignores file ownership and
        // modes, so remount with ownership enforced; a half-made volume
        // ejects through the same cleanup as any other failure below.
        let uid = crate::os::effective_uid().to_string();
        let gid = crate::os::effective_gid().to_string();
        command(NEWFS_APFS, &["-v", label, "-U", &uid, "-G", &gid, device])?;
        command(DISKUTIL, &["mountDisk", device])?;
        // Keep the checked mount open until the marker has been written.
        let root = crate::os::open_directory(mount)
            .map_err(|error| Error::io("cannot open new RAM volume", mount, &error))?;
        if disk_at(mount)?.as_deref() != Some(device) {
            return Err(Error::refused(format!(
                "new RAM disk {device} did not mount at {}",
                mount.display()
            )));
        }
        let node = volume_device_node(mount)?;
        crate::ram::remount_without_fsevents(mount, root, || remount_with_owners(&node))?;
        if disk_at(mount)?.as_deref() != Some(device) {
            return Err(Error::refused(format!(
                "new RAM disk {device} did not remount at {}",
                mount.display()
            )));
        }
        if !owners_enforced(mount) {
            return Err(Error::refused(format!(
                "new RAM disk {device} still ignores ownership after remount"
            )));
        }
        own_root(mount)?;
        let directory = crate::os::open_directory(mount)
            .map_err(|error| Error::io("cannot open new RAM volume", mount, &error))?;
        crate::os::set_directory_mode(&directory, 0o755)
            .map_err(|error| Error::io("cannot set new RAM volume permissions", mount, &error))?;
        let uuid = super::volume_uuid(mount)?
            .ok_or_else(|| Error::refused("cannot identify the new APFS RAM volume"))?;
        crate::ram::write_marker(mount, id, &uuid)
    };
    if let Err(error) = initialize() {
        if let Err(cleanup) = command(DISKUTIL, &["eject", device]) {
            return Err(Error::io_message(format!(
                "{error}; cleanup failed: {cleanup}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

/// Unmount the new volume and mount it again with ownership enforced.
///
/// `diskutil mount` needs the volume's device node: an unmounted volume has
/// no mount point to name. Ownership needs no privilege here, unlike
/// `diskutil enableOwnership`, which needs root.
fn remount_with_owners(node: &str) -> Result<()> {
    command(DISKUTIL, &["unmount", node])?;
    command(DISKUTIL, &["mount", "-mountOptions", "owners", node])?;
    Ok(())
}

#[derive(Deserialize)]
struct DiskInfo {
    #[serde(rename = "DeviceNode")]
    device_node: Option<String>,
}

/// The `/dev` node of the volume mounted at `mount`.
fn volume_device_node(mount: &Path) -> Result<String> {
    let mount = mount.to_string_lossy();
    let info = command(DISKUTIL, &["info", "-plist", &mount])?;
    let info: DiskInfo = plist::from_bytes(&info)
        .map_err(|error| Error::unknown_state(format!("invalid diskutil info: {error}")))?;
    info.device_node
        .filter(|node| node.starts_with("/dev/disk"))
        .ok_or_else(|| Error::unknown_state(format!("diskutil reports no device for {mount}")))
}

/// Whether the filesystem at `mount` enforces ownership: false while the
/// `MNT_IGNORE_OWNERSHIP` (`noowners`) flag is set. An unreadable path reads
/// as unenforced, so `create` refuses rather than marking a volume whose
/// mount cannot be verified.
pub(super) fn owners_enforced(mount: &Path) -> bool {
    let path = match CString::new(mount.as_os_str().as_bytes()) {
        Ok(path) => path,
        Err(_) => return false,
    };
    // SAFETY: statfs is a plain C output structure and accepts zero initialization.
    let mut status: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: path is terminated and status is a valid output buffer.
    if unsafe { libc::statfs(path.as_ptr(), &mut status) } != 0 {
        return false;
    }
    (status.f_flags & (libc::MNT_IGNORE_OWNERSHIP as u32)) == 0
}

/// Refuse a new volume whose root is not owned by this user: the marker and
/// the 0755 mode below need the owner, and a volume owned by someone else is
/// unusable without a privileged `chown`.
fn own_root(mount: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let owner = std::fs::metadata(mount)
        .map_err(|error| Error::io("cannot inspect new RAM volume", mount, &error))?
        .uid();
    if owner != crate::os::effective_uid() {
        return Err(Error::refused(format!(
            "new RAM disk at {} is owned by UID {owner}, not this user",
            mount.display()
        )));
    }
    Ok(())
}

pub(in crate::os) fn eject(mount: &Path, uuid: &str) -> Result<()> {
    let device = disk_at(mount)?.ok_or_else(|| {
        Error::refused(format!("no single-volume RAM image at {}", mount.display()))
    })?;
    if super::volume_uuid(mount)?.as_deref() != Some(uuid) {
        return Err(Error::refused("RAM volume changed before eject"));
    }
    command(DISKUTIL, &["eject", &device])?;
    Ok(())
}

fn is_whole_disk(device: &str) -> bool {
    device.strip_prefix("/dev/disk").is_some_and(|number| {
        !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[derive(Deserialize)]
struct DiskImages {
    images: Vec<DiskImage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct DiskImage {
    image_path: String,
    system_entities: Vec<Entity>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Entity {
    dev_entry: String,
    mount_point: Option<String>,
}

fn disk_at(mount: &Path) -> Result<Option<String>> {
    let info = command(HDIUTIL, &["info", "-plist"])?;
    let images: DiskImages = plist::from_bytes(&info)
        .map_err(|error| Error::unknown_state(format!("invalid hdiutil info: {error}")))?;
    // The image owns the raw disk, APFS container, and one mounted volume.
    // A different layout could contain other data, so leave it alone.
    Ok(images.images.into_iter().find_map(|image| {
        if !image.image_path.starts_with("ram://") {
            return None;
        }
        let [raw, container, volume] = image.system_entities.as_slice() else {
            return None;
        };
        (is_whole_disk(&raw.dev_entry)
            && is_whole_disk(&container.dev_entry)
            && raw.mount_point.is_none()
            && container.mount_point.is_none()
            && volume.mount_point.as_deref().map(Path::new) == Some(mount))
        .then(|| raw.dev_entry.clone())
    }))
}

fn command(program: &str, arguments: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| Error::io("cannot run", Path::new(program), &error))?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let diagnostic = if stderr.trim().is_empty() {
        &stdout
    } else {
        &stderr
    };
    Err(Error::refused(format!(
        "{program} {} failed ({}): {}",
        arguments.join(" "),
        output.status,
        diagnostic.trim()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Eject the test volume unless the test already did: a failed assertion
    /// must not leak a RAM disk at /Volumes.
    struct EjectOnDrop<'a> {
        mount: &'a Path,
        done: bool,
    }

    impl Drop for EjectOnDrop<'_> {
        fn drop(&mut self) {
            if !self.done {
                if let Ok(Some(uuid)) = super::super::volume_uuid(self.mount) {
                    let _ = eject(self.mount, &uuid);
                }
            }
        }
    }

    #[test]
    fn created_ram_disk_enforces_ownership() {
        let mount = PathBuf::from(format!("/Volumes/barge-test-owners-{}", std::process::id()));
        assert!(!mount.exists(), "stale test volume at {}", mount.display());
        let mut guard = EjectOnDrop {
            mount: &mount,
            done: false,
        };
        // 64 MiB: the smallest size APFS formats without complaint.
        create(&mount, 64 * 1024 * 1024, "BARGE-TEST-OWNERS").expect("create a small RAM disk");
        assert_eq!(std::fs::read(mount.join(".fseventsd/no_log")).unwrap(), b"");
        assert!(
            owners_enforced(&mount),
            "new RAM disk at {} must enforce ownership, not noowners",
            mount.display()
        );
        let info = command(DISKUTIL, &["info", &mount.to_string_lossy()])
            .expect("diskutil info reads the new volume");
        let info = String::from_utf8_lossy(&info);
        assert!(
            info.lines().any(|line| line
                .split_once(':')
                .is_some_and(|(key, value)| key.trim() == "Owners" && value.trim() == "Enabled")),
            "diskutil info must report Owners: Enabled, got:\n{info}"
        );
        let uuid = super::super::volume_uuid(&mount)
            .expect("volume identity reads")
            .expect("new RAM disk has a volume UUID");
        eject(&mount, &uuid).expect("eject the test RAM disk");
        guard.done = true;
        assert!(!mount.exists(), "eject detaches {}", mount.display());
    }
}
