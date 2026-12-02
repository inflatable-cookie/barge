//! Validation and checkout-relative resolution for `RunRequest.cwd`.

use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use crate::{Error, Result};

/// Maximum length in bytes of a validated `cwd` value.
pub const MAX_CWD_BYTES: usize = 4096;

/// Validate and normalise a `cwd` relative path.
///
/// Normalises `""` and `"."` to `None`. Rejects paths with a leading `/`,
/// empty components (including `//` and trailing `/`), `.` or `..` components,
/// NUL bytes, `.git` or anything under it, or lengths above [`MAX_CWD_BYTES`].
pub fn validate_cwd(cwd: Option<&str>) -> Result<Option<String>> {
    let Some(raw) = cwd else {
        return Ok(None);
    };
    if raw.is_empty() || raw == "." {
        return Ok(None);
    }
    if raw.len() > MAX_CWD_BYTES {
        return Err(Error::usage(format!(
            "cwd exceeds maximum length of {MAX_CWD_BYTES} bytes"
        )));
    }
    if raw.contains('\0') {
        return Err(Error::usage("cwd must not contain NUL bytes"));
    }
    if raw.starts_with('/') {
        return Err(Error::usage(
            "cwd must be a relative path without a leading '/'",
        ));
    }
    for part in raw.split('/') {
        if part.is_empty() {
            return Err(Error::usage(
                "cwd must not contain empty path components or a trailing '/'",
            ));
        }
        if part == ".." {
            return Err(Error::usage("cwd must not contain '..' components"));
        }
        if part == "." {
            return Err(Error::usage("cwd must not contain '.' components"));
        }
        if part == ".git" {
            return Err(Error::usage("cwd must not be .git or inside .git"));
        }
    }
    Ok(Some(raw.to_owned()))
}

/// Resolve `cwd` inside `checkout`, refusing missing paths, non-directories,
/// symlinks that escape `checkout`, and targets inside `.git`.
///
/// Returns `checkout` unchanged when `cwd` is `None` or normalises to `None`.
pub fn resolve_cwd(checkout: &Path, cwd: Option<&str>) -> Result<PathBuf> {
    let Some(cwd) = validate_cwd(cwd)? else {
        return Ok(checkout.to_path_buf());
    };
    let canonical_checkout = fs::canonicalize(checkout)
        .map_err(|error| Error::io("cannot resolve checkout for cwd", checkout, &error))?;

    let mut probe = checkout.to_path_buf();
    for part in cwd.split('/') {
        probe.push(part);
        match fs::symlink_metadata(&probe) {
            Ok(meta) if meta.file_type().is_symlink() => match fs::canonicalize(&probe) {
                Ok(resolved) => {
                    check_resolved_within(&canonical_checkout, &resolved, &cwd)?;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    if let Ok(target) = fs::read_link(&probe) {
                        if target.is_absolute() && !target.starts_with(&canonical_checkout) {
                            return Err(Error::refused(format!(
                                "cwd {cwd:?} resolves outside checkout"
                            )));
                        }
                    }
                    return Err(Error::refused(format!(
                        "cwd {cwd:?} does not exist in checkout"
                    )));
                }
                Err(error) if error.kind() == ErrorKind::NotADirectory => {
                    return Err(Error::refused(format!(
                        "cwd {cwd:?} is not a directory in checkout"
                    )));
                }
                Err(error) => {
                    return Err(Error::io("cannot resolve cwd", &probe, &error));
                }
            },
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return Err(Error::refused(format!(
                    "cwd {cwd:?} does not exist in checkout"
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotADirectory => {
                return Err(Error::refused(format!(
                    "cwd {cwd:?} is not a directory in checkout"
                )));
            }
            Err(error) => {
                return Err(Error::io("cannot inspect cwd", &probe, &error));
            }
        }
    }

    let resolved = fs::canonicalize(&probe).map_err(|error| match error.kind() {
        ErrorKind::NotFound => Error::refused(format!("cwd {cwd:?} does not exist in checkout")),
        ErrorKind::NotADirectory => {
            Error::refused(format!("cwd {cwd:?} is not a directory in checkout"))
        }
        _ => Error::io("cannot resolve cwd", &probe, &error),
    })?;
    check_resolved_within(&canonical_checkout, &resolved, &cwd)?;
    let meta = fs::metadata(&resolved)
        .map_err(|error| Error::io("cannot inspect cwd", &resolved, &error))?;
    if !meta.is_dir() {
        return Err(Error::refused(format!(
            "cwd {cwd:?} is not a directory in checkout"
        )));
    }
    let rel = resolved
        .strip_prefix(&canonical_checkout)
        .map_err(|_| Error::refused(format!("cwd {cwd:?} resolves outside checkout")))?;
    Ok(if rel.as_os_str().is_empty() {
        checkout.to_path_buf()
    } else {
        checkout.join(rel)
    })
}

fn check_resolved_within(canonical_checkout: &Path, resolved: &Path, cwd: &str) -> Result<()> {
    let Ok(rel) = resolved.strip_prefix(canonical_checkout) else {
        return Err(Error::refused(format!(
            "cwd {cwd:?} resolves outside checkout"
        )));
    };
    if rel
        .components()
        .any(|component| matches!(component, Component::Normal(name) if name == ".git"))
    {
        return Err(Error::refused(format!("cwd {cwd:?} resolves inside .git")));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::testing::TempDir;

    #[test]
    fn validation_table_accepts_and_rejects_expected_paths() {
        // Normalised to None
        for empty in [None, Some(""), Some(".")] {
            assert_eq!(validate_cwd(empty).unwrap(), None, "input {empty:?}");
        }

        // Accepted relative paths
        for valid in [
            "a",
            "crates/barge",
            "packages/my-app/src",
            ".cargo",
            "dir/.hidden",
            "foo.git",
            ".gitignore_dir",
        ] {
            assert_eq!(
                validate_cwd(Some(valid)).unwrap().as_deref(),
                Some(valid),
                "expected accept for {valid:?}"
            );
        }
        let max_len = "a".repeat(MAX_CWD_BYTES);
        assert_eq!(
            validate_cwd(Some(&max_len)).unwrap().as_deref(),
            Some(max_len.as_str())
        );

        // Rejected paths
        let too_long = "a".repeat(MAX_CWD_BYTES + 1);
        for invalid in [
            "/",
            "/abs",
            "/crates/barge",
            "..",
            "../outside",
            "a/../b",
            "a/..",
            "a/",
            "a//b",
            "./a",
            "a/./b",
            "a/.",
            "a\0b",
            ".git",
            ".git/hooks",
            "sub/.git",
            "sub/.git/objects",
            too_long.as_str(),
        ] {
            assert!(
                validate_cwd(Some(invalid)).is_err(),
                "expected reject for {invalid:?}"
            );
        }
    }

    #[test]
    fn resolve_cwd_handles_missing_files_and_symlink_escapes() {
        let temp = TempDir::new("resolve-cwd").unwrap();
        let checkout = temp.folder("checkout").unwrap();
        let outside = temp.folder("outside").unwrap();
        fs::create_dir_all(checkout.join("crates/app")).unwrap();
        fs::create_dir_all(checkout.join(".git/hooks")).unwrap();
        fs::write(checkout.join("file.txt"), "hi").unwrap();
        symlink(&outside, checkout.join("escape")).unwrap();
        symlink(checkout.join(".git"), checkout.join("git_link")).unwrap();
        symlink(checkout.join("crates/app"), checkout.join("app_link")).unwrap();

        assert_eq!(resolve_cwd(&checkout, None).unwrap(), checkout);
        assert_eq!(resolve_cwd(&checkout, Some(".")).unwrap(), checkout);
        assert_eq!(
            resolve_cwd(&checkout, Some("crates/app")).unwrap(),
            checkout.join("crates/app")
        );
        assert_eq!(
            resolve_cwd(&checkout, Some("app_link")).unwrap(),
            checkout.join("crates/app")
        );

        let missing = resolve_cwd(&checkout, Some("missing/dir")).unwrap_err();
        assert!(missing.message().contains("cwd"), "{missing}");
        let not_dir = resolve_cwd(&checkout, Some("file.txt")).unwrap_err();
        assert!(not_dir.message().contains("cwd"), "{not_dir}");
        let escaped = resolve_cwd(&checkout, Some("escape")).unwrap_err();
        assert!(escaped.message().contains("outside checkout"), "{escaped}");
        let git_escaped = resolve_cwd(&checkout, Some("git_link")).unwrap_err();
        assert!(git_escaped.message().contains(".git"), "{git_escaped}");
    }
}
