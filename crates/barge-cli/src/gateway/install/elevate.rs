use std::fs::{self, DirBuilder};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};

use barge::{Error, Result};
use barge_gateway::setup::{Command, ElevatedStep, ManagedFile, MANAGED};

use super::{ca_issuer, io_error, platform, refusal, Step};

pub(super) fn execute(step: &Step) -> Result<()> {
    match step {
        Step::Root(step) => elevated(step),
        #[cfg(target_os = "macos")]
        Step::RemoveBrokerSocket(path) => remove_broker_socket(path),
        Step::UserCommand(command) => run(command, false),
        Step::UserFile { file, create } => user_file(file, *create),
        Step::Payload {
            source,
            target,
            capability_group,
        } => root_payload(source, target, *capability_group),
        Step::RemovePayload { target, marker } => remove_payload(target, marker),
        Step::Trust {
            install,
            program,
            ca_root,
            external,
        } => {
            if *external {
                return ca_issuer(ca_root, program, true)?
                    .set_trust(*install)
                    .map_err(io_error);
            }
            let ca = ca_root;
            if *install {
                DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(ca)
                    .map_err(io_error)?;
            }
            let metadata = ca.symlink_metadata().map_err(io_error)?;
            if !metadata.is_dir()
                || metadata.uid() != super::identity().0
                || metadata.mode() & 0o077 != 0
            {
                return Err(Error::refused(format!(
                    "{} must be an owner-only CA directory",
                    ca.display()
                )));
            }
            ca_issuer(ca, program, false)?
                .set_trust(*install)
                .map_err(io_error)
        }
    }
}

#[cfg(target_os = "macos")]
fn remove_broker_socket(path: &Path) -> Result<()> {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    use std::os::unix::fs::FileTypeExt;
    use std::os::unix::net::UnixStream;

    let target = trusted_target(path)?;
    match target.symlink_metadata() {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == 0 && meta.mode() & 0o007 == 0 => {
        }
        Ok(_) => {
            return Err(Error::refused(format!(
                "untrusted socket {}",
                target.display()
            )))
        }
        Err(error) if error.kind() == NotFound => return Ok(()),
        Err(error) => return Err(io_error(error)),
    }
    match UnixStream::connect(&target) {
        Ok(_) => Err(Error::refused(format!(
            "broker still listening at {}",
            target.display()
        ))),
        Err(error) if error.kind() == NotFound => Ok(()),
        Err(error) if error.kind() == ConnectionRefused => run(
            &Command::new("/bin/rm", ["-f", platform::path_text(&target)?]),
            true,
        ),
        Err(error) => Err(io_error(error)),
    }
}

fn user_file(file: &ManagedFile, create: bool) -> Result<()> {
    match file.present() {
        Ok(true) => {
            if !create {
                fs::remove_file(&file.path).map_err(io_error)?;
            }
            return Ok(());
        }
        Ok(false) => {
            if !create {
                return Ok(());
            }
        }
        Err(_) => {
            // A Barge file with stale contents (for example the legacy
            // `gateway serve` verb) upgrades in place. Anything without the
            // ownership marker still refuses.
            if !create || !is_managed_content(&file.path) {
                return Err(Error::refused(unmanaged(&file.path)));
            }
        }
    }
    let parent_dir = parent(&file.path)?;
    fs::create_dir_all(parent_dir).map_err(io_error)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent_dir).map_err(io_error)?;
    staged
        .write_all(file.contents.as_bytes())
        .map_err(io_error)?;
    staged.as_file().sync_all().map_err(io_error)?;
    match staged.persist_noclobber(&file.path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
            if !is_managed_content(&file.path) {
                return Err(Error::refused(unmanaged(&file.path)));
            }
            // Upgrade: atomically replace the stale managed file.
            let parent_dir = parent(&file.path)?;
            let mut staged = tempfile::NamedTempFile::new_in(parent_dir).map_err(io_error)?;
            staged
                .write_all(file.contents.as_bytes())
                .map_err(io_error)?;
            staged.as_file().sync_all().map_err(io_error)?;
            staged
                .persist(&file.path)
                .map_err(|error| io_error(error.error))?;
            Ok(())
        }
        Err(error) => Err(io_error(error.error)),
    }
}

fn unmanaged(path: &Path) -> String {
    format!(
        "{} exists with contents or a file type Barge did not install",
        path.display()
    )
}

fn is_managed_content(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|contents| contents.contains(MANAGED))
}

fn elevated(step: &ElevatedStep) -> Result<()> {
    match step {
        ElevatedStep::Create(file) => {
            if file.present().map_err(refusal)? {
                return Ok(());
            }
            let target = trusted_target(&file.path)?;
            let mut staged = tempfile::NamedTempFile::new().map_err(io_error)?;
            staged
                .write_all(file.contents.as_bytes())
                .map_err(io_error)?;
            root_install(staged.path(), &target, "0644", "create", "")
        }
        ElevatedStep::Remove(file) => {
            if !file.present().map_err(refusal)? {
                return Ok(());
            }
            let target = trusted_target(&file.path)?;
            let mut staged = tempfile::NamedTempFile::new().map_err(io_error)?;
            staged
                .write_all(file.contents.as_bytes())
                .map_err(io_error)?;
            run(
                &Command::new(
                    "/bin/sh",
                    [
                        "-eu",
                        "-c",
                        "[ ! -L \"$2\" ] && /usr/bin/cmp -s \"$1\" \"$2\" && /bin/rm \"$2\"",
                        "barge-gateway-remove",
                        platform::path_text(staged.path())?,
                        platform::path_text(&target)?,
                    ],
                ),
                true,
            )
        }
        ElevatedStep::Run(command) => run(command, true),
    }
}

fn root_payload(source: &Path, target: &Path, capability_group: Option<u32>) -> Result<()> {
    let target = trusted_target(target)?;
    trusted_payload_slot(&target)?;
    let mut staged = tempfile::NamedTempFile::new().map_err(io_error)?;
    let mut source = fs::File::open(source).map_err(io_error)?;
    std::io::copy(&mut source, &mut staged).map_err(io_error)?;
    match capability_group {
        Some(group) => root_install(
            staged.path(),
            &target,
            "0750",
            "capability",
            &group.to_string(),
        ),
        None => root_install(staged.path(), &target, "0755", "replace", ""),
    }
}

fn remove_payload(target: &Path, marker: &ManagedFile) -> Result<()> {
    let target = trusted_target(target)?;
    trusted_payload_slot(&target)?;
    if !marker.present().map_err(refusal)? {
        return Err(Error::refused(format!(
            "ownership record {} is missing",
            marker.path.display()
        )));
    }
    run(
        &Command::new("/bin/rm", ["-f", platform::path_text(&target)?]),
        true,
    )
}

fn trusted_payload_slot(target: &Path) -> Result<()> {
    match target.symlink_metadata() {
        Ok(meta)
            if meta.is_file()
                && meta.uid() == 0
                && meta.nlink() == 1
                && meta.mode() & 0o022 == 0 => {}
        Ok(_) => {
            return Err(Error::refused(format!(
                "unexpected file at {}",
                target.display()
            )))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(io_error(error)),
    }
    Ok(())
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent()
        .ok_or_else(|| Error::refused(format!("{} requires a parent directory", path.display())))
}

fn trusted_target(path: &Path) -> Result<PathBuf> {
    #[cfg(target_os = "macos")]
    let path = path.strip_prefix("/etc").map_or_else(
        |_| path.to_owned(),
        |suffix| Path::new("/private/etc").join(suffix),
    );
    #[cfg(target_os = "linux")]
    let path = path.to_owned();

    for directory in parent(&path)?.ancestors() {
        match directory.symlink_metadata() {
            Ok(meta) if meta.is_dir() && protected_directory(directory, &path, &meta) => {}
            Ok(_) => {
                return Err(Error::refused(format!(
                    "{} must be a protected root-owned directory",
                    directory.display()
                )))
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_error(error)),
        }
    }
    Ok(path)
}

fn protected_directory(_directory: &Path, _target: &Path, meta: &fs::Metadata) -> bool {
    // Darwin's system runtime directory can be group-writable by daemon.
    #[cfg(target_os = "macos")]
    if _target == Path::new(barge_gateway::bind_broker::SOCKET_PATH)
        && _directory == Path::new("/private/var/run")
        && meta.gid() == 1
    {
        return meta.uid() == 0 && meta.mode() & 0o002 == 0;
    }
    protected_modes(meta.uid(), meta.gid(), meta.mode())
}

fn protected_modes(uid: u32, gid: u32, mode: u32) -> bool {
    // Fedora guests can ship / as root:root 0775. The root group is inside the
    // system trust boundary, while other groups and world write are refused.
    uid == 0 && mode & 0o002 == 0 && (mode & 0o020 == 0 || gid == 0)
}

// The file is published by hard link or rename only after the staged image has
// its final mode and, on Linux, its bind capability. Config creation never
// overwrites an entry that appeared after preflight.
fn root_install(source: &Path, target: &Path, mode: &str, action: &str, group: &str) -> Result<()> {
    const SCRIPT: &str = r#"
        umask 022
        dir=${2%/*}
        /bin/mkdir -p "$dir"
        tmp=$(/usr/bin/mktemp "$dir/.barge-gateway.XXXXXXXX")
        trap '/bin/rm -f "$tmp"' EXIT
        /usr/bin/install -m "$3" "$1" "$tmp"
        case "$4" in
            create)
                if [ -e "$2" ] || [ -L "$2" ]; then exit 1; fi
                /bin/ln "$tmp" "$2"
                ;;
            capability)
                /bin/chgrp "$5" "$tmp"
                /usr/sbin/setcap cap_net_bind_service=ep "$tmp"
                /bin/mv -f "$tmp" "$2"
                ;;
            replace)
                /bin/mv -f "$tmp" "$2"
                ;;
        esac
    "#;
    run(
        &Command::new(
            "/bin/sh",
            [
                "-eu",
                "-c",
                SCRIPT,
                "barge-gateway-install",
                platform::path_text(source)?,
                platform::path_text(target)?,
                mode,
                action,
                group,
            ],
        ),
        true,
    )
}

fn run(command: &Command, elevated: bool) -> Result<()> {
    let mut process = if elevated {
        let mut sudo = Process::new("/usr/bin/sudo");
        sudo.arg("--").arg(&command.program);
        sudo
    } else {
        Process::new(&command.program)
    };
    let output = process
        .args(&command.args)
        .stdin(Stdio::inherit())
        .output()
        .map_err(|error| Error::refused(format!("cannot run {command}: {error}")))?;
    if output.status.success() {
        Ok(())
    } else {
        // Print the executable and final diagnostic. Shell staging arguments
        // include script text and ephemeral files that don't help the operator.
        Err(Error::refused(format!(
            "{}{} exited with {}: {}",
            if elevated { "elevated " } else { "" },
            command.program.display(),
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_group_write_is_trusted_but_other_writers_are_refused() {
        assert!(protected_modes(0, 0, 0o775));
        assert!(protected_modes(0, 1000, 0o755));
        assert!(!protected_modes(0, 1000, 0o775));
        assert!(!protected_modes(0, 0, 0o777));
        assert!(!protected_modes(1000, 0, 0o755));
    }
}
