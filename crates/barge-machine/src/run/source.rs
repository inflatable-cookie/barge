//! The client probes a bounded set of ancestors and bundles the missing graph.
//! A temporary ref advertises the exact base without writing to the checkout.
//! Shallow checkouts bundle against their shallow boundary commits when the
//! mirror knows them, and otherwise send a shallow seed or tree archive.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use barge::run::{RunOwner, RunSource};
use flate2::{read::GzEncoder, Compression};

use crate::source_upload::{MAX_BUNDLE_BYTES, MAX_LEGACY_SOURCE_BYTES};
use crate::{resolve_submodule_url, RunSourceEncoding, MAX_SUBMODULE_DEPTH};

use crate::{Error, ErrorKind, Result};

const PROBE_COMMITS: &str = "--max-count=128";
// barged accepts a 64 MiB JSON body. Leave room for its envelope and base64.
pub(super) const MAX_SOURCE_BYTES: usize = MAX_LEGACY_SOURCE_BYTES as usize;

/// Describe the committed Git tree at HEAD of a checkout. The ordinary
/// source transfer builder decides how to send the tree to the daemon.
pub fn source_from_checkout(path: &Path) -> Result<(RunOwner, RunSource)> {
    let checkout = PathBuf::from(git_text(
        git_in(path).args(["rev-parse", "--show-toplevel"]),
    )?);
    let repo = git_text(git_in(&checkout).args(["config", "--get", "remote.origin.url"]))?;
    let sha = git_text(git_in(&checkout).args(["rev-parse", "HEAD", "HEAD^{tree}"]))?;
    let (base, tree) = sha
        .split_once('\n')
        .ok_or_else(|| Error::usage("cannot resolve HEAD and its tree"))?;
    let source = RunSource {
        repo,
        base: base.to_owned(),
        tree: tree.to_owned(),
        archive: None,
        bundle: None,
        patch: None,
    };
    Ok((RunOwner::Checkout(checkout), source))
}

enum SourceKind {
    SuppliedBundle(PathBuf),
    SuppliedArchive(PathBuf),
    Generate {
        checkout: PathBuf,
        object_format: String,
        objects: PathBuf,
        shallow_boundaries: Vec<String>,
    },
}

pub(super) struct Upload {
    pub(super) source: Option<Payload>,
    pub(super) patch: Vec<u8>,
}

pub(super) enum Payload {
    Bundle(SourceFile),
    Archive(SourceFile),
    Binary(RunSourceEncoding, SourceFile),
}

#[derive(Debug)]
pub(super) struct SourceFile {
    pub(super) file: File,
    pub(super) bytes: u64,
}

impl SourceFile {
    fn copy(input: impl Read, limit: u64) -> Result<Option<Self>> {
        let mut file = tempfile::tempfile()
            .map_err(|error| io_error("cannot create temporary source file", error))?;
        let bytes = io::copy(&mut input.take(limit.saturating_add(1)), &mut file)
            .map_err(|error| io_error("cannot write temporary source file", error))?;
        if bytes > limit {
            return Ok(None);
        }
        file.rewind()
            .map_err(|error| io_error("cannot rewind temporary source file", error))?;
        Ok(Some(Self { file, bytes }))
    }

    pub(super) fn into_bytes(self) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        (&self.file)
            .take(self.bytes)
            .read_to_end(&mut bytes)
            .map_err(|error| io_error("cannot read temporary source file", error))?;
        Ok(bytes)
    }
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
                shallow_boundaries,
            },
        })
    }

    pub(super) fn upload(
        self,
        have: &[String],
        patch: Option<&Path>,
        max_seed_bytes: Option<u64>,
    ) -> Result<Upload> {
        self.upload_with_limit(have, patch, MAX_SOURCE_BYTES, max_seed_bytes)
    }

    pub(super) fn upload_with_limit(
        self,
        have: &[String],
        patch: Option<&Path>,
        max_source_bytes: usize,
        max_seed_bytes: Option<u64>,
    ) -> Result<Upload> {
        let (base, ancestors) = self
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
        let legacy_limit = (max_source_bytes - patch.len()) as u64;
        let binary = max_seed_bytes.is_some();
        let bundle_limit = if binary {
            MAX_BUNDLE_BYTES
        } else {
            legacy_limit
        };
        let too_large_bundle =
            || Error::refused("run bundle and patch exceed the upload size limit");
        let too_large_archive =
            || Error::refused("run archive and patch exceed the upload size limit");
        let bundle = |file: SourceFile| {
            if file.bytes > legacy_limit {
                Payload::Binary(RunSourceEncoding::Bundle {}, file)
            } else {
                Payload::Bundle(file)
            }
        };

        let source = if have.contains(base) {
            None
        } else {
            Some(match self.kind {
                SourceKind::SuppliedBundle(path) => bundle(
                    SourceFile::copy(open_source(&path)?, bundle_limit)?
                        .ok_or_else(too_large_bundle)?,
                ),
                SourceKind::SuppliedArchive(path) => {
                    let file = open_source(&path)?;
                    if binary {
                        let gzip = GzEncoder::new(file, Compression::default());
                        let archive =
                            SourceFile::copy(gzip, legacy_limit)?.ok_or_else(too_large_archive)?;
                        Payload::Binary(RunSourceEncoding::ArchiveGzip {}, archive)
                    } else {
                        Payload::Archive(
                            SourceFile::copy(file, legacy_limit)?.ok_or_else(too_large_archive)?,
                        )
                    }
                }
                SourceKind::Generate {
                    checkout,
                    object_format,
                    objects,
                    shallow_boundaries,
                } => {
                    let can_bundle = shallow_boundaries.iter().all(|boundary| {
                        have.contains(boundary)
                            || have
                                .iter()
                                .any(|commit| is_ancestor(&checkout, boundary, commit))
                    });
                    if can_bundle {
                        let ranges = ancestors.iter().filter(|commit| have.contains(commit));
                        let file =
                            create_bundle(&object_format, &objects, base, ranges, bundle_limit)?
                                .ok_or_else(too_large_bundle)?;
                        bundle(file)
                    } else if let Some(seed) = max_seed_bytes
                        .filter(|&limit| limit > 0)
                        .map(|limit| create_seed(&checkout, base, limit))
                        .transpose()?
                        .flatten()
                    {
                        Payload::Binary(
                            RunSourceEncoding::Seed {
                                base: base.clone(),
                                boundaries: shallow_boundaries,
                            },
                            seed,
                        )
                    } else {
                        let archive = create_archive(&checkout, base, binary, legacy_limit)?
                            .ok_or_else(too_large_archive)?;
                        if binary {
                            Payload::Binary(RunSourceEncoding::ArchiveGzip {}, archive)
                        } else {
                            Payload::Archive(archive)
                        }
                    }
                }
            })
        };
        Ok(Upload { source, patch })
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
    limit: u64,
) -> Result<Option<SourceFile>> {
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
    capture_source(
        git_in_bundle()
            .args(["bundle", "create", "-", head])
            .args(known.map(|commit| format!("^{commit}")))
            .arg("--"),
        "git bundle create",
        limit,
    )
}

fn create_seed(checkout: &Path, base: &str, limit: u64) -> Result<Option<SourceFile>> {
    let mut revisions = tempfile::tempfile()
        .map_err(|error| io_error("cannot create seed revision file", error))?;
    writeln!(revisions, "{base}")
        .and_then(|()| revisions.rewind())
        .map_err(|error| io_error("cannot write seed revision", error))?;
    // The checkout supplies Git's shallow file, so this revision walk stops at
    // its boundaries. With no exclusions, the pack is self-contained.
    capture_source(
        git_in(checkout)
            .args(["pack-objects", "--stdout", "--revs"])
            .stdin(revisions),
        "git pack-objects",
        limit,
    )
}

fn create_archive(
    checkout: &Path,
    base: &str,
    gzip: bool,
    limit: u64,
) -> Result<Option<SourceFile>> {
    let format = if gzip {
        "--format=tar.gz"
    } else {
        "--format=tar"
    };
    capture_source(
        git_in(checkout).args(["archive", format, base]),
        "git archive",
        limit,
    )
}

fn capture_source(command: &mut Command, label: &str, limit: u64) -> Result<Option<SourceFile>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| io_error(&format!("cannot run {label}"), error))?;
    let Some(mut stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err(Error::new(ErrorKind::Io, "missing git stdout pipe"));
    };
    let file = std::thread::scope(|scope| {
        let stderr = child.stderr.take();
        let errors = scope.spawn(move || {
            let mut bytes = Vec::new();
            if let Some(mut stderr) = stderr {
                let _ = stderr.by_ref().take(64 * 1024).read_to_end(&mut bytes);
                let _ = io::copy(&mut stderr, &mut io::sink());
            }
            bytes
        });
        let file = SourceFile::copy(&mut stdout, limit);
        drop(stdout);
        if !matches!(file, Ok(Some(_))) {
            let _ = child.kill();
        }
        let status = child.wait();
        let errors = errors.join().unwrap_or_default();
        let file = file?;
        let status =
            status.map_err(|error| io_error(&format!("cannot wait for {label}"), error))?;
        if file.is_some() && !status.success() {
            return Err(Error::refused(format!(
                "{label} failed: {}",
                String::from_utf8_lossy(&errors).trim()
            )));
        }
        Ok(file)
    })?;
    Ok(file)
}

fn open_source(path: &Path) -> Result<File> {
    File::open(path).map_err(|error| io_error(&format!("cannot open {}", path.display()), error))
}

fn read_file(path: &Path, limit: usize, over_limit_message: &str) -> Result<Vec<u8>> {
    let opened = open_source(path)?;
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

/// The URLs the source's `.gitmodules` names, nested ones included where the
/// checkout holds them. The credential relay answers for these.
pub(super) fn submodule_urls(checkout: &Path, source: &RunSource) -> Vec<String> {
    // The patched tree where the checkout has it, else the base commit.
    let tree = format!("{}^{{tree}}", source.tree);
    let patched = git_text(git_in(checkout).args(["cat-file", "-e", &tree])).is_ok();
    let revision = if patched { &source.tree } else { &source.base };
    let mut urls = Vec::new();
    collect_submodule_urls(checkout, revision, &source.repo, 0, &mut urls);
    urls
}

fn collect_submodule_urls(
    checkout: &Path,
    revision: &str,
    parent_url: &str,
    depth: usize,
    urls: &mut Vec<String>,
) {
    // A tree with no `.gitmodules` fails here and declares nothing.
    let Ok(listing) = git_text(git_in(checkout).args([
        "config",
        "-z",
        "--blob",
        &format!("{revision}:.gitmodules"),
        "--get-regexp",
        r"^submodule\..*\.(path|url)$",
    ])) else {
        return;
    };
    let mut modules = BTreeMap::<&str, (Option<&str>, Option<&str>)>::new();
    for (key, value) in listing
        .split('\0')
        .filter_map(|entry| entry.split_once('\n'))
    {
        match key.rsplit_once('.') {
            Some((name, "path")) => modules.entry(name).or_default().0 = Some(value),
            Some((name, "url")) => modules.entry(name).or_default().1 = Some(value),
            _ => {}
        }
    }
    for (path, url) in modules.into_values() {
        let Some(Ok(url)) = url.map(|url| resolve_submodule_url(parent_url, url)) else {
            continue;
        };
        let nested = path.filter(|path| {
            depth < MAX_SUBMODULE_DEPTH
                && Path::new(path)
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
                && checkout.join(path).join(".git").exists()
        });
        if let Some(path) = nested {
            let gitlink = format!("{revision}:{path}");
            if let Ok(commit) = git_text(git_in(checkout).args(["rev-parse", &gitlink])) {
                collect_submodule_urls(&checkout.join(path), &commit, &url, depth + 1, urls);
            }
        }
        urls.push(url);
    }
}

fn git_in(path: &Path) -> Command {
    let mut git = Command::new("git");
    git.current_dir(path)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_OBJECT_DIRECTORY")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_SHALLOW_FILE")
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
