//! Validate self-contained packs in a private bare repository before publishing
//! them. Git owns the shallow merge when a mirror already exists.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::path::Path;

use barge_machine::auth;

use super::{
    git_stdout, isolated_git_command, mirror_dir, run_git, sanitize_mirror_config, HostEnv,
};
use crate::{Error, Result};

pub(crate) fn validate_boundaries(base: &str, boundaries: &[String]) -> Result<()> {
    let full_oid =
        |oid: &str| oid.len() == base.len() && auth::decode(oid, base.len() / 2).is_some();
    if !matches!(base.len(), 40 | 64) || !full_oid(base) {
        return Err(Error::new("seed base must be a full Git commit ID"));
    }
    if boundaries.is_empty()
        || !boundaries.iter().all(|oid| full_oid(oid))
        || boundaries.iter().collect::<BTreeSet<_>>().len() != boundaries.len()
    {
        return Err(Error::new(
            "seed boundaries must be distinct full Git commit IDs",
        ));
    }
    Ok(())
}

pub(crate) fn apply(
    host: &HostEnv,
    mirror_root: &Path,
    pack: File,
    bytes: u64,
    base: &str,
    boundaries: &[String],
) -> Result<()> {
    let scratch = tempfile::Builder::new()
        .prefix(".barge-seed-")
        .tempdir_in(mirror_root)
        .map_err(seed_io)?;
    let quarantine = scratch.path();
    let format = if base.len() == 64 { "sha256" } else { "sha1" };
    run_git(
        isolated_git_command(host)
            .args(["init", "--bare", "--quiet", "--template="])
            .arg(format!("--object-format={format}"))
            .arg(quarantine),
        "git init seed quarantine",
    )?;
    fs::write(
        quarantine.join("shallow"),
        format!("{}\n", boundaries.join("\n")),
    )
    .map_err(seed_io)?;
    let git = || {
        let mut git = isolated_git_command(host);
        git.arg("--git-dir").arg(quarantine);
        git
    };
    let indexed = git_stdout(
        git()
            .args(["index-pack", "--strict", "--stdin"])
            .stdin(pack),
        "git index-pack --strict",
    )?;
    let pack_id = indexed
        .strip_prefix("pack\t")
        .filter(|id| auth::decode(id, base.len() / 2).is_some())
        .ok_or_else(|| Error::new("invalid output from git index-pack"))?;
    if fs::metadata(quarantine.join(format!("objects/pack/pack-{pack_id}.pack")))
        .map_err(seed_io)?
        .len()
        != bytes
    {
        return Err(Error::new("seed pack has trailing data"));
    }

    run_git(
        git().args(["fsck", "--strict", "--no-dangling", base]),
        "git fsck seed",
    )?;
    let reachable = git_stdout(git().args(["rev-list", base, "--"]), "git rev-list seed")?;
    let mut missing: BTreeSet<&str> = boundaries.iter().map(String::as_str).collect();
    for commit in reachable.lines() {
        missing.remove(commit);
    }
    if reachable.lines().next() != Some(base) || !missing.is_empty() {
        return Err(Error::new(
            "seed base and boundaries must be commits reachable from the base",
        ));
    }
    let pinned = format!("refs/barge-uploads/{base}");
    run_git(
        git().args(["update-ref", &pinned, base]),
        "git update-ref seed",
    )?;

    let mirror = mirror_dir(mirror_root);
    if !mirror.exists() {
        fs::rename(quarantine, mirror).map_err(seed_io)?;
        return Ok(());
    }

    // Sanitize any existing mirror config and fetch from the validated local
    // repo. Git keeps existing shallow entries and adds only boundaries needed
    // by the newly fetched ref.
    sanitize_mirror_config(&mirror)?;
    run_git(
        isolated_git_command(host)
            .args(["-c", "protocol.file.allow=always"])
            .arg("--git-dir")
            .arg(&mirror)
            .args([
                "fetch",
                "--update-shallow",
                "--no-tags",
                "--no-write-fetch-head",
                "--no-auto-maintenance",
            ])
            .arg(quarantine)
            .arg(format!("{pinned}:{pinned}")),
        "git fetch shallow seed",
    )?;
    Ok(())
}

fn seed_io(error: std::io::Error) -> Error {
    Error::new(format!("cannot stage shallow seed: {error}"))
}
