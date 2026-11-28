//! The client probes a bounded set of ancestors and bundles the missing graph.
//! A temporary ref advertises the exact base without writing to the checkout.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;

use barge::run::RunSource;

use crate::{Error, ErrorKind, Result};

const PROBE_COMMITS: &str = "--max-count=128";
// barged accepts a 64 MiB JSON body. Leave room for its envelope and base64.
const MAX_SOURCE_BYTES: usize = 47 * 1024 * 1024;

pub(super) enum Bundle {
    Supplied(PathBuf),
    Generate {
        checkout: PathBuf,
        object_format: String,
        objects: PathBuf,
    },
}

pub(super) struct Source {
    pub(super) commits: Vec<String>,
    bundle: Bundle,
}

impl Source {
    pub(super) fn prepare(
        source: &RunSource,
        checkout: impl FnOnce() -> Result<PathBuf>,
    ) -> Result<Self> {
        if !(7..=64).contains(&source.base.len())
            || !source.base.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::usage("run source base must be a Git commit SHA"));
        }
        if let Some(path) = &source.bundle {
            return Ok(Self {
                commits: vec![source.base.clone()],
                bundle: Bundle::Supplied(path.clone()),
            });
        }
        let checkout = checkout()?;
        let mut git = git_in(&checkout);
        let object_format = git_text(git.args(["rev-parse", "--show-object-format"]))?;
        let mut git = git_in(&checkout);
        let objects = git_text(git.args([
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "objects",
        ]))?;
        let mut git = git_in(&checkout);
        let commits = git_text(git.args(["rev-list", PROBE_COMMITS, &source.base, "--"]))?
            .lines()
            .map(str::to_owned)
            .collect();
        Ok(Self {
            commits,
            bundle: Bundle::Generate {
                checkout,
                object_format,
                objects: PathBuf::from(objects),
            },
        })
    }

    pub(super) fn upload(
        self,
        have: &[String],
        patch: Option<&Path>,
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let (base, exclusions) = self
            .commits
            .split_first()
            .ok_or_else(|| Error::usage("run source base has no commit"))?;
        let patch = patch
            .map(|path| read_file(path, MAX_SOURCE_BYTES))
            .transpose()?
            .unwrap_or_default();
        let limit = MAX_SOURCE_BYTES - patch.len();
        let bundle = if have.contains(base) {
            Vec::new()
        } else {
            match self.bundle {
                Bundle::Supplied(path) => read_file(&path, limit)?,
                Bundle::Generate {
                    checkout,
                    object_format,
                    objects,
                } => {
                    let ranges = exclusions.iter().filter(|commit| have.contains(commit));
                    create_bundle(&checkout, &object_format, &objects, base, ranges, limit)?
                }
            }
        };
        Ok((bundle, patch))
    }
}

fn create_bundle<'a>(
    checkout: &Path,
    object_format: &str,
    objects: &Path,
    base: &str,
    known: impl Iterator<Item = &'a String>,
    limit: usize,
) -> Result<Vec<u8>> {
    let mut git = git_in(checkout);
    if git_text(git.args(["rev-parse", "--is-shallow-repository"]))? == "true" {
        return Err(Error::refused(
            "cannot generate a run bundle from a shallow checkout",
        ));
    }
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
    read_file(&output, limit)
}

fn read_file(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let opened = File::open(path)
        .map_err(|error| io_error(&format!("cannot open {}", path.display()), error))?;
    let mut bytes = Vec::new();
    opened
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_error(&format!("cannot read {}", path.display()), error))?;
    if bytes.len() > limit {
        return Err(Error::refused(
            "run bundle and patch exceed the upload size limit",
        ));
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
