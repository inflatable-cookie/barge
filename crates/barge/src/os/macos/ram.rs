//! Attach and detach only disk-image devices reported by macOS as RAM.

use std::path::Path;
use std::process::{Command, Stdio};

use serde::Deserialize;

use crate::{Error, Result};

const HDIUTIL: &str = "/usr/bin/hdiutil";
const DISKUTIL: &str = "/usr/sbin/diskutil";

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
        command(DISKUTIL, &["eraseVolume", "APFS", label, device])?;
        if disk_at(mount)?.as_deref() != Some(device) {
            return Err(Error::refused(format!(
                "new RAM disk {device} did not mount at {}",
                mount.display()
            )));
        }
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
