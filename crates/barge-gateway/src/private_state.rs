use std::fs::{self, DirBuilder, File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use tempfile::NamedTempFile;
use tokio::net::{UnixListener, UnixStream};

use crate::error::invalid;
use crate::{Error, HandoffError};

pub(crate) fn uid() -> u32 {
    // SAFETY: geteuid takes no arguments and has no preconditions.
    unsafe { libc::geteuid() }
}

pub(crate) fn private_dir(path: &Path) -> Result<(), Error> {
    match DirBuilder::new().mode(0o700).recursive(true).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.into()),
    }
    check_dir(path)
}

pub(crate) fn check_dir(path: &Path) -> Result<(), Error> {
    let parent = fs::symlink_metadata(path)?;
    if parent.is_dir() && owner_only(&parent) {
        Ok(())
    } else {
        Err(invalid(format!(
            "gateway directory {} must be owner-only and cannot be a symlink",
            path.display()
        )))
    }
}

fn owner_only(metadata: &Metadata) -> bool {
    metadata.uid() == uid() && metadata.mode() & 0o077 == 0
}

pub(crate) fn parent(path: &Path) -> Result<&Path, Error> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            invalid(format!(
                "gateway path {} needs a parent directory",
                path.display()
            ))
        })
}

pub(crate) fn try_lock(path: &Path) -> Result<Option<File>, Error> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !owner_only(&metadata) || metadata.nlink() != 1 {
        return Err(invalid(format!(
            "gateway lock {} must be an owner-only regular file",
            path.display()
        )));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Check that a transferred lock refers to the same file as the election path.
/// The duplicate keeps the donor's flock until both processes close it.
pub(crate) fn adopt_lock(file: File, path: &Path) -> Result<File, Error> {
    let descriptor = file.metadata()?;
    let expected = fs::symlink_metadata(path)?;
    if !expected.is_file()
        || !owner_only(&expected)
        || expected.nlink() != 1
        || (descriptor.dev(), descriptor.ino()) != (expected.dev(), expected.ino())
    {
        return Err(HandoffError::InvalidOffer(
            "handoff lock does not match the gateway lock file".to_owned(),
        )
        .into());
    }
    Ok(file)
}

pub(crate) fn read_file(path: &Path) -> io::Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let metadata = file.metadata()?;
    if metadata.is_file() && owner_only(&metadata) && metadata.nlink() == 1 {
        Ok(file)
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must be an owner-only regular file", path.display()),
        ))
    }
}

/// An error before the rename leaves the old file in place. The inner result
/// is the directory sync after the new file has become visible.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<io::Result<()>, Error> {
    let parent = parent(path)?;
    let directory = File::open(parent)?;
    let mut staged = NamedTempFile::new_in(parent)?;
    staged.write_all(bytes)?;
    staged.as_file().sync_all()?;
    staged.persist(path).map_err(|error| error.error)?;
    Ok(directory.sync_all())
}

pub(crate) fn check_socket(path: &Path) -> Result<(), Error> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_socket() || metadata.uid() != uid() {
        return Err(invalid(format!(
            "gateway control path {} must be a socket owned by this user",
            path.display()
        )));
    }
    if !owner_only(&metadata) {
        // The host binds in an owner-only directory, then narrows the socket
        // mode. An election contender can arrive between those operations.
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "gateway control socket permissions are not ready",
        )
        .into());
    }
    Ok(())
}

pub(crate) async fn bind_control(path: &Path) -> Result<(UnixListener, RemoveOnDrop), Error> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_socket() && metadata.uid() == uid() => {
            match UnixStream::connect(path).await {
                Ok(_) => {
                    return Err(invalid(format!(
                        "gateway socket {} already has a listener",
                        path.display()
                    )))
                }
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(path)?
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(_) => {
            return Err(invalid(format!(
                "refusing to replace gateway control path {}",
                path.display()
            )))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let listener = UnixListener::bind(path)?;
    let cleanup = RemoveOnDrop::new(path.to_owned());
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok((listener, cleanup))
}

pub(crate) fn check_peer(stream: &UnixStream) -> Result<(), Error> {
    if stream.peer_cred()?.uid() == uid() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "gateway peer has a different user ID",
        )
        .into())
    }
}

#[derive(Debug, Default)]
pub(crate) struct RemoveOnDrop(Option<PathBuf>);

impl RemoveOnDrop {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    pub(crate) fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let Some(path) = &self.0 else {
            return;
        };
        if let Err(error) = fs::remove_file(path) {
            if error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), %error, "could not remove gateway runtime file");
            }
        }
    }
}
