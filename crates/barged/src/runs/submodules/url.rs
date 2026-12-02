//! Submodule `.gitmodules` parsing, path safety guards, relative URL
//! resolution, mirror key normalisation, and credential redaction.

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Component, Path};

use crate::runs::exec::HostEnv;
use crate::runs::git::{git_command, run_git};
use crate::{Error, Result};

/// A parsed gitlink entry (`160000`) from an index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Gitlink {
    pub(super) oid: String,
    pub(super) path: String,
}

/// Read all `160000` gitlink entries from the checked-out index in `dir`.
pub(super) fn read_gitlinks(host: &HostEnv, dir: &Path) -> Result<Vec<Gitlink>> {
    let output = run_git(
        git_command(host)
            .arg("-C")
            .arg(dir)
            .args(["ls-files", "--stage", "-z"]),
        "git ls-files --stage",
    )?;
    let mut links = Vec::new();
    for entry in output.stdout.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let line = std::str::from_utf8(entry)
            .map_err(|_| Error::new("git ls-files returned a non-UTF-8 submodule path"))?;
        let Some((meta, path)) = line.split_once('\t') else {
            continue;
        };
        let mut parts = meta.split_whitespace();
        let Some(mode) = parts.next() else {
            continue;
        };
        if mode != "160000" {
            continue;
        }
        let Some(oid) = parts.next() else {
            continue;
        };
        links.push(Gitlink {
            oid: oid.to_owned(),
            path: path.to_owned(),
        });
    }
    Ok(links)
}

/// Read `submodule.<name>.path` -> `url` mappings from `.gitmodules` in `dir`.
pub(super) fn read_gitmodules_urls(host: &HostEnv, dir: &Path) -> Result<BTreeMap<String, String>> {
    let path = dir.join(".gitmodules");
    let meta = fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            Error::new(".gitmodules is missing for gitlinked submodules")
        } else {
            Error::new(format!("cannot inspect .gitmodules: {error}"))
        }
    })?;
    if !meta.is_file() {
        return Err(Error::new(".gitmodules must be a regular file"));
    }
    // Open once without following symlinks so `git config` reads the regular file.
    let _file = OpenOptions::new()
        .read(true)
        .open(&path)
        .map_err(|error| Error::new(format!("cannot open .gitmodules: {error}")))?;
    let output = run_git(
        git_command(host)
            .args(["config", "--file"])
            .arg(&path)
            .args(["--list", "-z"]),
        "git config --file .gitmodules",
    )?;
    parse_gitmodules_list_z(&output.stdout)
}

fn parse_gitmodules_list_z(bytes: &[u8]) -> Result<BTreeMap<String, String>> {
    let mut paths: BTreeMap<String, String> = BTreeMap::new();
    let mut urls: BTreeMap<String, String> = BTreeMap::new();
    for entry in bytes.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let text = std::str::from_utf8(entry)
            .map_err(|_| Error::new(".gitmodules contains non-UTF-8 text"))?;
        let Some((key, value)) = text.split_once('\n') else {
            continue;
        };
        let Some(rest) = key.strip_prefix("submodule.") else {
            continue;
        };
        let Some((name, field)) = rest.rsplit_once('.') else {
            continue;
        };
        match field {
            "path" => {
                paths.insert(name.to_owned(), value.to_owned());
            }
            "url" => {
                urls.insert(name.to_owned(), value.to_owned());
            }
            _ => {}
        }
    }
    let mut by_path = BTreeMap::new();
    for (name, path) in paths {
        if let Some(url) = urls.get(&name) {
            if by_path.insert(path.clone(), url.clone()).is_some() {
                return Err(Error::new(format!(
                    ".gitmodules declares submodule path {path:?} more than once"
                )));
            }
        }
    }
    Ok(by_path)
}

/// Validate a gitlink relative submodule path against traversal or `.git`.
pub(super) fn validate_rel_submodule_path(path: &str) -> Result<()> {
    if path.is_empty() || path.contains('\0') {
        return Err(Error::new("path must not be empty"));
    }
    let rel = Path::new(path);
    let mut count = 0;
    for component in rel.components() {
        match component {
            Component::Normal(seg) => {
                count += 1;
                if seg.to_string_lossy().eq_ignore_ascii_case(".git") {
                    return Err(Error::new("path cannot enter .git"));
                }
            }
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err(Error::new("path must be a normalised relative path"));
            }
        }
    }
    if count == 0 {
        return Err(Error::new("path must not be empty"));
    }
    Ok(())
}

/// Reject any existing symlink component along `rel_path` under `base`.
pub(super) fn ensure_no_symlinks(base: &Path, rel_path: &str) -> Result<()> {
    let mut current = base.to_path_buf();
    for component in Path::new(rel_path).components() {
        let Component::Normal(seg) = component else {
            return Err(Error::new("invalid submodule path component"));
        };
        current.push(seg);
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(Error::new(format!(
                    "submodule path component {} is a symlink",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::new(format!(
                    "cannot inspect {}: {error}",
                    current.display()
                )));
            }
        }
    }
    Ok(())
}

/// Validate a resolved submodule remote URL before passing it to `git`.
pub(super) fn validate_git_url(url: &str) -> Result<()> {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('-')
        || trimmed
            .chars()
            .any(|ch| ch == '\0' || ch == '\r' || ch == '\n')
    {
        return Err(Error::new("submodule URL is invalid"));
    }
    Ok(())
}

fn is_relative_url(url: &str) -> bool {
    url == "." || url == ".." || url.starts_with("./") || url.starts_with("../")
}

/// Resolve a relative submodule URL (`./...` or `../...`) against `parent_url`
/// when `parent_url` is a network URL; otherwise refuse.
pub(crate) fn resolve_submodule_url(parent_url: &str, raw_url: &str) -> Result<String> {
    let raw = raw_url.trim();
    if !is_relative_url(raw) {
        return Ok(raw.to_owned());
    }
    let parent = parse_network_base(parent_url).ok_or_else(|| {
        Error::new(format!(
            "relative URL cannot resolve because parent source {:?} is not a network URL",
            redact_url_credentials(parent_url)
        ))
    })?;
    let mut segments = parent.segments;
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if segments.pop().is_none() {
                    return Err(Error::new(
                        "relative URL climbs above the parent repository root",
                    ));
                }
            }
            other => segments.push(other.to_owned()),
        }
    }
    if segments.is_empty() {
        return Err(Error::new("resolved submodule URL has no repository path"));
    }
    Ok(match parent.kind {
        NetworkBaseKind::Scheme { scheme, authority } => {
            format!("{scheme}://{authority}/{}", segments.join("/"))
        }
        NetworkBaseKind::Scp { user_host } => {
            format!("{user_host}:{}", segments.join("/"))
        }
    })
}

enum NetworkBaseKind {
    Scheme { scheme: String, authority: String },
    Scp { user_host: String },
}

struct NetworkBase {
    kind: NetworkBaseKind,
    segments: Vec<String>,
}

fn parse_network_base(url: &str) -> Option<NetworkBase> {
    let trimmed = url.trim().trim_end_matches('/');
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let scheme_lower = scheme.to_ascii_lowercase();
        if !matches!(scheme_lower.as_str(), "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = match rest.split_once('/') {
            Some((auth, path)) => (auth, path),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.chars().any(char::is_whitespace) {
            return None;
        }
        let segments = path
            .split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        return Some(NetworkBase {
            kind: NetworkBaseKind::Scheme {
                scheme: scheme_lower,
                authority: authority.to_owned(),
            },
            segments,
        });
    }
    if let Some((user_host, path)) = trimmed.split_once(':') {
        if !user_host.is_empty()
            && user_host.len() > 1
            && !user_host.contains('/')
            && !user_host.contains('\\')
            && !user_host.chars().any(char::is_whitespace)
            && !path.is_empty()
        {
            let segments = path
                .split('/')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            return Some(NetworkBase {
                kind: NetworkBaseKind::Scp {
                    user_host: user_host.to_owned(),
                },
                segments,
            });
        }
    }
    None
}

/// Remove any embedded userinfo password (or HTTP/HTTPS userinfo) before
/// displaying a repository URL in error messages or logs.
pub(crate) fn redact_url_credentials(url: &str) -> String {
    let trimmed = url.trim();
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let (authority, tail) = match rest.split_once('/') {
            Some((auth, path)) => (auth, Some(path)),
            None => (rest, None),
        };
        if let Some((userinfo, host)) = authority.rsplit_once('@') {
            let scheme_lower = scheme.to_ascii_lowercase();
            let cleaned_auth = if matches!(scheme_lower.as_str(), "http" | "https") {
                host.to_owned()
            } else if let Some((user, _)) = userinfo.split_once(':') {
                format!("{user}@{host}")
            } else {
                authority.to_owned()
            };
            return match tail {
                Some(path) => format!("{scheme}://{cleaned_auth}/{path}"),
                None => format!("{scheme}://{cleaned_auth}"),
            };
        }
    }
    trimmed.to_owned()
}

/// Normalise a submodule URL for keying its bare mirror cache.
pub(crate) fn normalize_mirror_url(url: &str, rewrite_hosts: &[String]) -> String {
    let mut work = url.trim().to_owned();
    if let Some((user_host, path)) = split_scp(&work) {
        let host = user_host
            .rsplit_once('@')
            .map_or(user_host, |(_, h)| h)
            .to_ascii_lowercase();
        if rewrite_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&host))
            && user_host.starts_with("git@")
        {
            work = format!("https://{host}/{}", path.trim_start_matches('/'));
        } else {
            let user = user_host
                .rsplit_once('@')
                .map(|(u, _)| format!("{u}@"))
                .unwrap_or_default();
            work = format!("ssh://{user}{host}/{}", path.trim_start_matches('/'));
        }
    }

    if let Some((scheme, rest)) = work.split_once("://") {
        let scheme_lower = scheme.to_ascii_lowercase();
        let (authority, path) = match rest.split_once('/') {
            Some((auth, path)) => (auth, path),
            None => (rest, ""),
        };
        let (userinfo, host_port) = match authority.rsplit_once('@') {
            Some((user, host)) => (Some(user), host),
            None => (None, authority),
        };
        let host_lower = host_port.to_ascii_lowercase();
        let clean_path = strip_git_suffix(path);
        if scheme_lower == "ssh"
            && userinfo.is_some_and(|u| u == "git")
            && rewrite_hosts
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(&host_lower))
        {
            return if clean_path.is_empty() {
                format!("https://{host_lower}")
            } else {
                format!("https://{host_lower}/{clean_path}")
            };
        }
        let cleaned_auth = if matches!(scheme_lower.as_str(), "http" | "https") {
            host_lower
        } else if let Some(user) = userinfo {
            let user_only = user.split_once(':').map_or(user, |(u, _)| u);
            format!("{user_only}@{host_lower}")
        } else {
            host_lower
        };
        return if clean_path.is_empty() {
            format!("{scheme_lower}://{cleaned_auth}")
        } else {
            format!("{scheme_lower}://{cleaned_auth}/{clean_path}")
        };
    }

    strip_git_suffix(&work).to_owned()
}

fn split_scp(url: &str) -> Option<(&str, &str)> {
    if url.contains("://") {
        return None;
    }
    let (user_host, path) = url.split_once(':')?;
    if user_host.len() > 1 && !user_host.contains('/') && !user_host.contains('\\') {
        Some((user_host, path))
    } else {
        None
    }
}

fn strip_git_suffix(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_urls_resolve_against_network_sources_and_refuse_local() {
        assert_eq!(
            resolve_submodule_url("https://github.com/org/super.git", "../sub.git").unwrap(),
            "https://github.com/org/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("https://github.com/org/super.git/", "../sub.git").unwrap(),
            "https://github.com/org/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("ssh://git@example.test:2222/team/super.git", "../sub.git")
                .unwrap(),
            "ssh://git@example.test:2222/team/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("git@github.com:org/super.git", "../sub.git").unwrap(),
            "git@github.com:org/sub.git"
        );
        assert_eq!(
            resolve_submodule_url("https://github.com/org/super.git", "./nested/sub.git").unwrap(),
            "https://github.com/org/super.git/nested/sub.git"
        );
        assert!(resolve_submodule_url("/Users/tom/src/super", "../sub.git").is_err());
        assert!(resolve_submodule_url("file:///tmp/super.git", "../sub.git").is_err());
        assert!(
            resolve_submodule_url("https://github.com/org/super.git", "../../../x.git").is_err()
        );
    }

    #[test]
    fn mirror_url_normalisation_and_credential_redaction() {
        let hosts = vec!["github.com".to_string()];
        let a = normalize_mirror_url("https://GitHub.COM/Org/Repo.git/", &hosts);
        let b = normalize_mirror_url("ssh://git@github.com/Org/Repo", &hosts);
        let c = normalize_mirror_url("git@github.com:Org/Repo.git", &hosts);
        let d = normalize_mirror_url("https://user:secret@github.com/Org/Repo.git", &hosts);
        assert_eq!(a, "https://github.com/Org/Repo");
        assert_eq!(b, a);
        assert_eq!(c, a);
        assert_eq!(d, a);

        assert_eq!(
            redact_url_credentials("https://x-access-token:ghp_secret@github.com/org/repo.git"),
            "https://github.com/org/repo.git"
        );
        assert_eq!(
            redact_url_credentials("ssh://git:pass@example.test/org/repo.git"),
            "ssh://git@example.test/org/repo.git"
        );
    }

    #[test]
    fn parse_gitmodules_extracts_paths_and_urls() {
        let data = b"submodule.ext/a.path\nexternal/a\x00submodule.ext/a.url\n../a.git\x00submodule.ext/b.path\nexternal/b\x00submodule.ext/b.url\nhttps://example.test/b.git\x00";
        let map = parse_gitmodules_list_z(data).unwrap();
        assert_eq!(map.get("external/a").unwrap(), "../a.git");
        assert_eq!(map.get("external/b").unwrap(), "https://example.test/b.git");
    }
}
