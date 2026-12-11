//! Git repository URLs and credential paths: what a run's source declares and
//! whether a credential request falls inside it. The initiator's relay and
//! `barged`'s named `git` secrets share these rules.

use crate::secrets::extract_repo_host;

/// How deep `barged` materialises nested submodules.
pub const MAX_SUBMODULE_DEPTH: usize = 4;

/// The path of a Git credential request, ready to compare: no leading slash,
/// no `.git` suffix, lowercase. `None` for anything that is not a plain
/// repository path.
pub fn normalize_git_path(raw: &str) -> Option<String> {
    let trimmed = raw.strip_prefix('/').unwrap_or(raw);
    if trimmed.is_empty()
        || trimmed.chars().any(|ch| ch.is_whitespace() || ch == '\0')
        || trimmed.contains('?')
        || trimmed.contains('#')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return None;
    }
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    if without_git.is_empty() {
        return None;
    }
    Some(without_git.to_ascii_lowercase())
}

/// Whether a [normalised](normalize_git_path) path falls under `raw_prefix`:
/// the prefix itself or anything below it. For the path lists an operator
/// writes; a run's declared repositories are matched exactly.
pub fn git_path_matches(normalized_path: &str, raw_prefix: &str) -> bool {
    let trimmed = raw_prefix.strip_prefix('/').unwrap_or(raw_prefix);
    let clean = trimmed
        .strip_suffix(".git")
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    if clean.is_empty() {
        return false;
    }
    if clean.ends_with('/') {
        return normalized_path.starts_with(&clean);
    }
    normalized_path
        .strip_prefix(&clean)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// What Git LFS asks credentials for beside the repository itself.
const LFS_SUFFIXES: [&str; 4] = [
    ".git/info/lfs",
    ".git/info/lfs/objects/batch",
    ".git/info/lfs/locks",
    ".git/info/lfs/locks/verify",
];

/// Whether a normalised path is the repository `raw_repo` or its LFS endpoint.
/// Hosts nest repositories, so nothing else below it counts.
fn is_repository(normalized_path: &str, raw_repo: &str) -> bool {
    normalize_git_path(raw_repo).is_some_and(|repo| {
        normalized_path
            .strip_prefix(&repo)
            .is_some_and(|rest| rest.is_empty() || LFS_SUFFIXES.contains(&rest))
    })
}

/// The `host/path` a repository URL names, for the URL and SCP forms with a
/// host. A local path declares nothing.
pub(crate) fn declared_repo(url: &str) -> Option<String> {
    let host = extract_repo_host(url)?;
    let trimmed = url.trim();
    let path = match trimmed.split_once("://") {
        Some((_, rest)) => rest.split_once('/')?.1,
        None => trimmed.split_once(':')?.1,
    };
    // A trailing slash would turn one repository into an owner prefix.
    let path = path.trim_matches('/');
    (!path.is_empty()).then(|| format!("{host}/{path}"))
}

/// Whether one of the `host/path` entries in `repos` covers `path` on `host`.
/// An entry ending in `/` covers everything under that owner; any other is one
/// repository. The caller has already held `host` to its allowed hosts.
pub(crate) fn declares(repos: &[String], host: &str, path: &str) -> bool {
    let bare = |host: &str| -> String {
        let name = match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        };
        name.to_ascii_lowercase()
    };
    repos.iter().any(|repo| {
        repo.split_once('/').is_some_and(|(declared, entry)| {
            bare(declared) == bare(host)
                && if entry.ends_with('/') {
                    git_path_matches(path, entry)
                } else {
                    is_repository(path, entry)
                }
        })
    })
}

/// Why a relative submodule URL cannot be resolved against its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmoduleUrlError {
    /// The parent is not a network URL.
    LocalParent,
    /// The URL climbs above the parent repository's root.
    AboveRoot,
    /// Nothing is left of the repository path.
    NoPath,
}

/// Resolve a relative submodule URL (`./...` or `../...`) against `parent_url`;
/// any other URL is returned as it is.
pub fn resolve_submodule_url(
    parent_url: &str,
    raw_url: &str,
) -> std::result::Result<String, SubmoduleUrlError> {
    let raw = raw_url.trim();
    if !(raw == "." || raw == ".." || raw.starts_with("./") || raw.starts_with("../")) {
        return Ok(raw.to_owned());
    }
    let (prefix, path) = split_network_base(parent_url).ok_or(SubmoduleUrlError::LocalParent)?;
    let mut segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                segments.pop().ok_or(SubmoduleUrlError::AboveRoot)?;
            }
            other => segments.push(other),
        }
    }
    if segments.is_empty() {
        return Err(SubmoduleUrlError::NoPath);
    }
    Ok(format!("{prefix}{}", segments.join("/")))
}

/// A network URL as the text before its path and the path: `https://host/` and
/// `owner/repo`, or `git@host:` and `owner/repo`.
fn split_network_base(url: &str) -> Option<(String, &str)> {
    let trimmed = url.trim().trim_end_matches('/');
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let scheme = scheme.to_ascii_lowercase();
        if !matches!(scheme.as_str(), "https" | "http" | "ssh" | "git") {
            return None;
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        if authority.is_empty() || authority.chars().any(char::is_whitespace) {
            return None;
        }
        return Some((format!("{scheme}://{authority}/"), path));
    }
    let (user_host, path) = trimmed.split_once(':')?;
    // One letter before the colon is a drive, not a host.
    if user_host.len() < 2
        || user_host.contains(['/', '\\'])
        || user_host.chars().any(char::is_whitespace)
        || path.is_empty()
    {
        return None;
    }
    Some((format!("{user_host}:"), path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_url_declares_its_host_and_path_only() {
        for url in [
            "https://github.com/Org/Repo.git",
            "https://user@github.com/Org/Repo.git/",
            "ssh://git@github.com:22/Org/Repo.git",
            "git@github.com:Org/Repo.git",
        ] {
            assert_eq!(
                declared_repo(url).as_deref(),
                Some("github.com/Org/Repo.git"),
                "{url}"
            );
        }
        for url in [
            "/srv/repo.git",
            "file:///srv/repo.git",
            "https://github.com/",
            "repo",
        ] {
            assert_eq!(declared_repo(url), None, "{url}");
        }
    }

    #[test]
    fn a_declared_repository_covers_itself_and_not_its_neighbours() {
        let repos = ["github.com/org/repo".to_owned(), "git.example/team/".into()];
        let covers = |host: &str, path: &str| {
            normalize_git_path(path).is_some_and(|path| declares(&repos, host, &path))
        };
        for path in [
            "org/repo",
            "ORG/Repo.git",
            "org/repo.git/info/lfs",
            "org/repo.git/info/lfs/locks/verify",
        ] {
            assert!(covers("GitHub.com", path), "{path}");
        }
        assert!(covers("git.example:8443", "team/anything.git"));
        for path in [
            "org",
            "org/repo2",
            "org/repo.github",
            "org/repo/other",
            "org/repo.git/other",
            "org/repo/info/lfs",
            "org/repo.git/info/lfs/other",
            "other/repo",
            "org/repo/../x",
        ] {
            assert!(!covers("github.com", path), "{path}");
        }
        assert!(!covers("evil.example", "org/repo"));
        assert!(!covers("git.example", "teammate/repo"));
    }

    #[test]
    fn relative_submodule_urls_resolve_against_network_parents() {
        for (parent, raw, resolved) in [
            ("https://h/o/app.git", "../lib.git", "https://h/o/lib.git"),
            ("git@h:o/app.git", "./sub", "git@h:o/app.git/sub"),
            ("ssh://git@h/o/app/", "../../x/y", "ssh://git@h/x/y"),
            ("/local/app", "https://h/o/r", "https://h/o/r"),
        ] {
            assert_eq!(
                resolve_submodule_url(parent, raw).as_deref(),
                Ok(resolved),
                "{parent} {raw}"
            );
        }
        for (parent, raw, error) in [
            ("/local/app", "../lib", SubmoduleUrlError::LocalParent),
            ("https://h/app", "../../lib", SubmoduleUrlError::AboveRoot),
            ("https://h/app", "..", SubmoduleUrlError::NoPath),
        ] {
            assert_eq!(resolve_submodule_url(parent, raw), Err(error), "{raw}");
        }
    }
}
