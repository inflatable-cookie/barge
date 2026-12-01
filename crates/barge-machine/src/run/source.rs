//! The client probes a bounded set of ancestors and bundles the missing graph.
//! A temporary ref advertises the exact base without writing to the checkout.
//! Shallow checkouts bundle against their shallow boundary commits when the
//! mirror knows them, and otherwise fall back to a `git archive` tar stream.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use barge::run::{RunSource, RunSourceMode};

use crate::{Error, ErrorKind, Result};

const PROBE_COMMITS: &str = "--max-count=128";
// barged accepts a 64 MiB JSON body. Leave room for its envelope and base64.
pub(super) const MAX_SOURCE_BYTES: usize = 47 * 1024 * 1024;

enum SourceKind {
    SuppliedBundle(PathBuf),
    SuppliedArchive(PathBuf),
    Generate {
        checkout: PathBuf,
        object_format: String,
        objects: PathBuf,
        is_shallow: bool,
        shallow_boundaries: Vec<String>,
    },
}

pub(super) struct Upload {
    pub(super) bundle: Vec<u8>,
    pub(super) archive: Vec<u8>,
    pub(super) patch: Vec<u8>,
    pub(super) mode: RunSourceMode,
}

pub(super) struct Source {
    pub(super) commits: Vec<String>,
    kind: SourceKind,
}

impl Source {
    pub(super) fn prepare(
        source: &RunSource,
        checkout: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<Self> {
        if !valid_sha(&source.base) {
            return Err(Error::usage("run source base must be a Git commit SHA"));
        }
        if source.bundle.is_some() && source.archive.is_some() {
            return Err(Error::usage(
                "run source cannot specify both bundle and archive",
            ));
        }
        if let Some(path) = &source.bundle {
            return Ok(Self {
                commits: vec![source.base.clone()],
                kind: SourceKind::SuppliedBundle(path.clone()),
            });
        }
        if let Some(path) = &source.archive {
            return Ok(Self {
                commits: vec![source.base.clone()],
                kind: SourceKind::SuppliedArchive(path.clone()),
            });
        }
        let checkout = checkout()?;
        let object_format =
            git_text(git_in(&checkout).args(["rev-parse", "--show-object-format"]))?;
        let objects = git_text(git_in(&checkout).args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]))?;
        let is_shallow =
            git_text(git_in(&checkout).args(["rev-parse", "--is-shallow-repository"]))? == "true";
        let mut commits: Vec<String> =
            git_text(git_in(&checkout).args(["rev-list", PROBE_COMMITS, &source.base, "--"]))?
                .lines()
                .map(str::to_owned)
                .collect();
        let shallow_boundaries = if is_shallow {
            if let Some(base_sha) = commits.first().cloned() {
                let shallow_path = git_text(git_in(&checkout).args([
                    "rev-parse",
                    "--path-format=absolute",
                    "--git-path",
                    "shallow",
                ]))?;
                let boundaries = read_shallow_boundaries(
                    &checkout,
                    Path::new(&shallow_path),
                    &base_sha,
                    &commits,
                )?;
                for boundary in &boundaries {
                    if !commits.contains(boundary) {
                        commits.push(boundary.clone());
                    }
                }
                boundaries
            } else {
                Vec::new()
            }
        } else {
            Vec::new()
        };
        Ok(Self {
            commits,
            kind: SourceKind::Generate {
                checkout,
                object_format,
                objects: PathBuf::from(objects),
                is_shallow,
                shallow_boundaries,
            },
        })
    }

    pub(super) fn upload(self, have: &[String], patch: Option<&Path>) -> Result<Upload> {
        self.upload_with_limit(have, patch, MAX_SOURCE_BYTES)
    }

    pub(super) fn upload_with_limit(
        self,
        have: &[String],
        patch: Option<&Path>,
        max_source_bytes: usize,
    ) -> Result<Upload> {
        let (base, exclusions) = self
            .commits
            .split_first()
            .ok_or_else(|| Error::usage("run source base has no commit"))?;
        let patch = patch
            .map(|path| {
                read_file(
                    path,
                    max_source_bytes,
                    "run source and patch exceed the upload size limit",
                )
            })
            .transpose()?
            .unwrap_or_default();
        let limit = max_source_bytes - patch.len();
        if have.contains(base) {
            return Ok(Upload {
                bundle: Vec::new(),
                archive: Vec::new(),
                patch,
                mode: RunSourceMode::Bundle,
            });
        }
        match self.kind {
            SourceKind::SuppliedBundle(path) => {
                let bundle = read_file(
                    &path,
                    limit,
                    "run bundle and patch exceed the upload size limit",
                )?;
                Ok(Upload {
                    bundle,
                    archive: Vec::new(),
                    patch,
                    mode: RunSourceMode::Bundle,
                })
            }
            SourceKind::SuppliedArchive(path) => {
                let archive = read_file(
                    &path,
                    limit,
                    "run archive and patch exceed the upload size limit",
                )?;
                Ok(Upload {
                    bundle: Vec::new(),
                    archive,
                    patch,
                    mode: RunSourceMode::Archive,
                })
            }
            SourceKind::Generate {
                checkout,
                object_format,
                objects,
                is_shallow,
                shallow_boundaries,
            } => {
                let can_bundle = !is_shallow
                    || (!shallow_boundaries.is_empty()
                        && shallow_boundaries.iter().all(|boundary| {
                            have.contains(boundary)
                                || have
                                    .iter()
                                    .any(|commit| is_ancestor(&checkout, boundary, commit))
                        }));
                if can_bundle {
                    let ranges = exclusions.iter().filter(|commit| have.contains(commit));
                    let bundle = create_bundle(&object_format, &objects, base, ranges, limit)?;
                    Ok(Upload {
                        bundle,
                        archive: Vec::new(),
                        patch,
                        mode: RunSourceMode::Bundle,
                    })
                } else {
                    let archive = create_archive(&checkout, base, limit)?;
                    Ok(Upload {
                        bundle: Vec::new(),
                        archive,
                        patch,
                        mode: RunSourceMode::Archive,
                    })
                }
            }
        }
    }
}

fn valid_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn read_shallow_boundaries(
    checkout: &Path,
    shallow_path: &Path,
    base: &str,
    known_ancestors: &[String],
) -> Result<Vec<String>> {
    if !shallow_path.is_file() {
        return Ok(Vec::new());
    }
    let contents = fs::read_to_string(shallow_path)
        .map_err(|error| io_error(&format!("cannot read {}", shallow_path.display()), error))?;
    let mut reachable = Vec::new();
    for line in contents.lines() {
        let sha = line.trim();
        if sha.is_empty() {
            continue;
        }
        if !valid_sha(sha) {
            return Err(Error::refused(format!(
                "invalid commit SHA {sha:?} in shallow file {}",
                shallow_path.display()
            )));
        }
        let sha = sha.to_owned();
        if !reachable.contains(&sha)
            && (known_ancestors.contains(&sha) || is_ancestor(checkout, &sha, base))
        {
            reachable.push(sha);
        }
    }
    Ok(reachable)
}

fn is_ancestor(checkout: &Path, ancestor: &str, descendant: &str) -> bool {
    git_in(checkout)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .output()
        .is_ok_and(|output| output.status.success())
}

fn create_bundle<'a>(
    object_format: &str,
    objects: &Path,
    base: &str,
    known: impl Iterator<Item = &'a String>,
    limit: usize,
) -> Result<Vec<u8>> {
    let repo =
        tempfile::tempdir().map_err(|error| io_error("cannot create bundle directory", error))?;
    let mut git = git_in(repo.path());
    git_text(git.args([
        "init",
        "--bare",
        "--template=",
        &format!("--object-format={object_format}"),
    ]))?;

    let git_in_bundle = || {
        let mut git = git_in(repo.path());
        git.args(["-c", "core.hooksPath=/dev/null"])
            .env("GIT_OBJECT_DIRECTORY", objects);
        git
    };
    let head = "refs/heads/barge-run";
    git_text(git_in_bundle().args(["update-ref", head, base]))?;
    let output = repo.path().join("source.bundle");
    git_text(
        git_in_bundle()
            .args(["bundle", "create"])
            .arg(&output)
            .arg(head)
            .args(known.map(|commit| format!("^{commit}")))
            .arg("--"),
    )?;
    read_file(
        &output,
        limit,
        "run bundle and patch exceed the upload size limit",
    )
}

fn create_archive(checkout: &Path, base: &str, limit: usize) -> Result<Vec<u8>> {
    let mut command = git_in(checkout);
    command
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "archive",
            "--format=tar",
            base,
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command
        .spawn()
        .map_err(|error| io_error("cannot run git archive", error))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| Error::new(ErrorKind::Io, "git archive stdout was not piped"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| Error::new(ErrorKind::Io, "git archive stderr was not piped"))?;

    let (bytes, err_bytes) = std::thread::scope(|scope| {
        let err_thread = scope.spawn(move || {
            let mut err_buf = Vec::new();
            let mut stderr = stderr;
            let _ = stderr.read_to_end(&mut err_buf);
            err_buf
        });
        let mut bytes = Vec::new();
        let read_result = stdout
            .by_ref()
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes);
        if bytes.len() > limit {
            let _ = child.kill();
            let _ = child.wait();
            let _ = err_thread.join();
            return Err(Error::refused(
                "run archive and patch exceed the upload size limit",
            ));
        }
        if let Err(error) = read_result {
            let _ = child.kill();
            let _ = child.wait();
            let _ = err_thread.join();
            return Err(io_error("cannot read git archive output", error));
        }
        let err_bytes = err_thread.join().unwrap_or_default();
        Ok((bytes, err_bytes))
    })?;

    let status = child
        .wait()
        .map_err(|error| io_error("cannot wait for git archive", error))?;
    if !status.success() {
        return Err(Error::refused(format!(
            "git archive failed: {}",
            String::from_utf8_lossy(&err_bytes).trim()
        )));
    }
    Ok(bytes)
}

fn read_file(path: &Path, limit: usize, over_limit_message: &str) -> Result<Vec<u8>> {
    let opened = File::open(path)
        .map_err(|error| io_error(&format!("cannot open {}", path.display()), error))?;
    let mut bytes = Vec::new();
    opened
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(&format!("cannot read {}", path.display()), error))?;
    if bytes.len() > limit {
        return Err(Error::refused(over_limit_message));
    }
    Ok(bytes)
}

fn git_in(path: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_INDEX_FILE")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    git
}

fn git_text(command: &mut Command) -> Result<String> {
    let output = command
        .output()
        .map_err(|error| io_error("cannot run git", error))?;
    if !output.status.success() {
        return Err(Error::refused(format!(
            "git {} failed: {}",
            command
                .get_args()
                .next()
                .unwrap_or_default()
                .to_string_lossy(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    String::from_utf8(output.stdout)
        .map(|text| text.trim_end_matches('\n').to_owned())
        .map_err(|error| Error::new(ErrorKind::Io, format!("non-UTF-8 git output: {error}")))
}

fn io_error(action: &str, error: io::Error) -> Error {
    Error::new(ErrorKind::Io, format!("{action}: {error}"))
}
