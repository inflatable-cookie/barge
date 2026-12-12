//! Repair only the opened, eligible directory after a permission-denied claim.

use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

pub(crate) fn rename_with_owner_write(directory: &File, from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(test)]
    if DENIED_PATH.with(|path| path.borrow().as_deref() == Some(from)) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "simulated foreign owner",
        ));
    }
    match crate::os::rename_no_replace(from, to) {
        Err(error) if matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM)) => {
            add_owner_write(directory, from)?;
            crate::os::rename_no_replace(from, to)
        }
        result => result,
    }
}

fn add_owner_write(directory: &File, path: &Path) -> io::Result<()> {
    let opened = directory.metadata()?;
    let named = fs::symlink_metadata(path)?;
    if !opened.is_dir()
        || !named.is_dir()
        || (opened.dev(), opened.ino()) != (named.dev(), named.ino())
        || opened.uid() != crate::os::effective_uid()
        || opened.mode() & 0o200 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "directory is not an owned read-only claim",
        ));
    }
    directory.set_permissions(Permissions::from_mode(opened.mode() | 0o200))
}

#[cfg(test)]
thread_local! {
    pub(crate) static DENIED_PATH: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn repair_requires_same_owned_directory_and_never_follows_a_symlink() {
        let temp = crate::testing::TempDir::new("claim-permissions").unwrap();
        let dir = temp.path().join("dir");
        let link = temp.path().join("link");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, Permissions::from_mode(0o555)).unwrap();
        let fd = crate::os::open_directory(&dir).unwrap();
        symlink(&dir, &link).unwrap();
        assert!(add_owner_write(&fd, &link).is_err());
        assert_eq!(fd.metadata().unwrap().mode() & 0o777, 0o555);
        add_owner_write(&fd, &dir).unwrap();
        assert_eq!(fd.metadata().unwrap().mode() & 0o777, 0o755);
    }
}
