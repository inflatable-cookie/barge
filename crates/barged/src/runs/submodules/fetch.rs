//! Bounded git fetch into per-URL submodule mirrors, enforcing cumulative
//! fetched bytes, run budget, cancellation, and credential redaction.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use crate::runs::exec::HostEnv;
use crate::runs::git::{self, isolated_git_command, mirror_fetch_git_command, run_git};
use crate::runs::git_credentials::SecretRedactor;
use crate::runs::submodules::{MaterializeState, SubmoduleFailure};
use crate::runs::RunBudget;

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const MAX_STDERR_BYTES: u64 = 64 * 1024;

/// Fetch commit `oid` from `resolved_url` into the bare mirror inside `mirror_root`,
/// counting newly written bytes against `state.cfg.max_submodule_bytes`.
pub(super) fn fetch_into_mirror(
    state: &mut MaterializeState<'_>,
    mirror_root: &Path,
    sub_path: &str,
    resolved_url: &str,
    safe_url: &str,
    oid: &str,
) -> std::result::Result<(), SubmoduleFailure> {
    if state.fetched_bytes >= state.cfg.max_submodule_bytes {
        return Err(SubmoduleFailure::Failed(format!(
            "submodule {sub_path:?} ({safe_url}) exceeds max_submodule_bytes limit of {} bytes",
            state.cfg.max_submodule_bytes
        )));
    }
    let object_format = (oid.len() == 64).then_some("sha256");
    let mirror = git::ensure_bare_mirror_with_format(state.cfg.host, mirror_root, object_format)
        .map_err(|error| {
            SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
                "cannot prepare mirror for submodule {sub_path:?} ({safe_url}): {error}"
            )))
        })?;

    let objects_dir = mirror.join("objects");
    let before_bytes = dir_apparent_bytes(&objects_dir);
    let remaining_cap = state
        .cfg
        .max_submodule_bytes
        .saturating_sub(state.fetched_bytes);

    let ctx = FetchContext {
        host: state.cfg.host,
        mirror: &mirror,
        git_env: state.cfg.git_env,
        objects_dir: &objects_dir,
        before_bytes,
        budget: state.cfg.budget,
        cancelled: state.cfg.cancelled,
        sub_path,
        safe_url,
        redactor: state.cfg.redactor,
    };

    let first_attempt = run_bounded_fetch(
        &ctx,
        &["fetch", "--no-tags", "--depth=1", "--", resolved_url, oid],
        remaining_cap,
    );

    if let Err(FetchOutcome::Submodule(failure)) = first_attempt {
        return Err(failure);
    }

    if let Err(FetchOutcome::GitFailed(detail)) = first_attempt {
        if server_refuses_unadvertised(&detail) {
            let current_delta = dir_apparent_bytes(&objects_dir).saturating_sub(before_bytes);
            let retry_remaining = remaining_cap.saturating_sub(current_delta);
            let retry = run_bounded_fetch(
                &ctx,
                &[
                    "fetch",
                    "--no-tags",
                    "--",
                    resolved_url,
                    "refs/heads/*:refs/barge-sub-heads/*",
                ],
                retry_remaining,
            );
            if let Err(failure) = retry {
                let reason = match failure {
                    FetchOutcome::Submodule(f) => return Err(f),
                    FetchOutcome::GitFailed(msg) => msg,
                };
                return Err(SubmoduleFailure::Failed(state.cfg.redactor.redact_str(
                    &format!("failed to fetch submodule {sub_path:?} ({safe_url}): {reason}"),
                )));
            }
        } else {
            return Err(SubmoduleFailure::Failed(state.cfg.redactor.redact_str(
                &format!("failed to fetch submodule {sub_path:?} ({safe_url}): {detail}"),
            )));
        }
    }

    let after_bytes = dir_apparent_bytes(&objects_dir);
    let delta = after_bytes.saturating_sub(before_bytes);
    state.fetched_bytes = state.fetched_bytes.saturating_add(delta);
    if state.fetched_bytes > state.cfg.max_submodule_bytes {
        return Err(SubmoduleFailure::Failed(format!(
            "submodule {sub_path:?} ({safe_url}) fetched {} bytes, exceeding max_submodule_bytes limit of {} bytes",
            state.fetched_bytes, state.cfg.max_submodule_bytes
        )));
    }

    let present = git::commits_present(state.cfg.host, mirror_root, &[oid.to_owned()]).map_err(
        |error| {
            SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
                "cannot verify fetched commit {oid} for submodule {sub_path:?} ({safe_url}): {error}"
            )))
        },
    )?;
    if !present.iter().any(|found| found == oid) {
        return Err(SubmoduleFailure::Failed(format!(
            "missing commit {oid} for submodule {sub_path:?} ({safe_url})"
        )));
    }

    let ref_name = format!("refs/barge-sub/{oid}");
    run_git(
        isolated_git_command(state.cfg.host)
            .arg("--git-dir")
            .arg(&mirror)
            .args(["update-ref", &ref_name, oid]),
        "git update-ref",
    )
    .map_err(|error| {
        SubmoduleFailure::Failed(state.cfg.redactor.redact_str(&format!(
            "cannot pin commit {oid} for submodule {sub_path:?} ({safe_url}): {error}"
        )))
    })?;

    Ok(())
}

struct FetchContext<'a> {
    host: &'a HostEnv,
    mirror: &'a Path,
    git_env: &'a BTreeMap<String, String>,
    objects_dir: &'a Path,
    before_bytes: u64,
    budget: RunBudget<'a>,
    cancelled: &'a Arc<AtomicBool>,
    sub_path: &'a str,
    safe_url: &'a str,
    redactor: &'a SecretRedactor,
}

enum FetchOutcome {
    Submodule(SubmoduleFailure),
    GitFailed(String),
}

fn run_bounded_fetch(
    ctx: &FetchContext<'_>,
    args: &[&str],
    remaining_cap: u64,
) -> std::result::Result<(), FetchOutcome> {
    let mut cmd = mirror_fetch_git_command(ctx.host);
    for (key, value) in ctx.git_env {
        if key == "GIT_CONFIG_COUNT"
            || key.starts_with("GIT_CONFIG_KEY_")
            || key.starts_with("GIT_CONFIG_VALUE_")
            || key == "SSH_AUTH_SOCK"
        {
            cmd.env(key, value);
        }
    }
    cmd.arg("--git-dir")
        .arg(ctx.mirror)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    // SAFETY: `setpgid(0, 0)` is async-signal-safe per POSIX.1-2008 and keeps
    // `git` and any transport/credential helper in a dedicated process group.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|error| {
        FetchOutcome::Submodule(SubmoduleFailure::Failed(format!(
            "cannot run git fetch for submodule {:?} ({}): {error}",
            ctx.sub_path, ctx.safe_url
        )))
    })?;
    let pgid = child.id();
    let stderr_pipe = child.stderr.take();
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = pipe.by_ref().take(MAX_STDERR_BYTES).read_to_end(&mut buf);
            let _ = io::copy(&mut pipe, &mut io::sink());
        }
        buf
    });

    let status = loop {
        if ctx.cancelled.load(Ordering::SeqCst) {
            kill_group(pgid, &mut child);
            let _ = stderr_thread.join();
            cleanup_temp_objects(ctx.objects_dir);
            return Err(FetchOutcome::Submodule(SubmoduleFailure::Cancelled));
        }
        if ctx.budget.remaining().is_zero() {
            kill_group(pgid, &mut child);
            let _ = stderr_thread.join();
            cleanup_temp_objects(ctx.objects_dir);
            return Err(FetchOutcome::Submodule(SubmoduleFailure::BudgetExpired));
        }
        let fetched = dir_apparent_bytes(ctx.objects_dir).saturating_sub(ctx.before_bytes);
        if fetched > remaining_cap {
            kill_group(pgid, &mut child);
            let _ = stderr_thread.join();
            cleanup_temp_objects(ctx.objects_dir);
            return Err(FetchOutcome::Submodule(SubmoduleFailure::Failed(format!(
                "submodule {:?} ({}) exceeded max_submodule_bytes limit",
                ctx.sub_path, ctx.safe_url
            ))));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => thread::sleep(POLL_INTERVAL),
            Err(error) => {
                kill_group(pgid, &mut child);
                let _ = stderr_thread.join();
                cleanup_temp_objects(ctx.objects_dir);
                return Err(FetchOutcome::Submodule(SubmoduleFailure::Failed(format!(
                    "cannot wait for git fetch of submodule {:?} ({}): {error}",
                    ctx.sub_path, ctx.safe_url
                ))));
            }
        }
    };

    let stderr = stderr_thread.join().unwrap_or_default();
    if !status.success() {
        cleanup_temp_objects(ctx.objects_dir);
        let raw_detail = String::from_utf8_lossy(&stderr).trim().to_string();
        let detail = if raw_detail.is_empty() {
            format!("git fetch exited with status {status}")
        } else {
            ctx.redactor.redact_str(&raw_detail)
        };
        return Err(FetchOutcome::GitFailed(detail));
    }
    Ok(())
}

fn kill_group(pgid: u32, child: &mut Child) {
    if let Ok(pgid_i32) = i32::try_from(pgid) {
        // SAFETY: `pgid_i32` is our child's own process group created via `setpgid(0, 0)`.
        unsafe {
            libc::kill(-pgid_i32, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn cleanup_temp_objects(objects_dir: &Path) {
    let pack_dir = objects_dir.join("pack");
    if let Ok(entries) = fs::read_dir(&pack_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("tmp_") {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    if let Ok(entries) = fs::read_dir(objects_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("incoming-") {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
    }
}

fn server_refuses_unadvertised(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    lower.contains("unadvertised object") || lower.contains("not allow request for unadvertised")
}

fn dir_apparent_bytes(root: &Path) -> u64 {
    let mut stack = vec![root.to_path_buf()];
    let mut total = 0u64;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue;
            }
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                if let Ok(meta) = entry.metadata() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use barge::testing::TempDir;

    use super::*;
    use crate::power::SystemClock;

    #[test]
    fn run_bounded_fetch_forwards_ssh_auth_sock_and_git_config_from_git_env() {
        let temp = TempDir::new("barged-sub-fetch-env").unwrap();
        let bin = temp.folder("bin").unwrap();
        let mirror = temp.folder("mirror.git").unwrap();
        let objects_dir = mirror.join("objects");
        fs::create_dir_all(&objects_dir).unwrap();
        let log_path = temp.child("git-env.log");
        let fake_git = bin.join("git");
        fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\nprintf 'SSH_AUTH_SOCK=%s\\nGIT_CONFIG_COUNT=%s\\nHOME=%s\\nUNRELATED=%s\\n' \"${{SSH_AUTH_SOCK-}}\" \"${{GIT_CONFIG_COUNT-}}\" \"${{HOME-}}\" \"${{UNRELATED_SECRET-}}\" > \"{}\"\n",
                log_path.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();

        let host = HostEnv {
            home: temp.child("owner-home"),
            path: format!("{}:/usr/bin:/bin", bin.display()),
            user: "owner".to_string(),
            transient_units: false,
        };
        let git_env = BTreeMap::from([
            (
                "SSH_AUTH_SOCK".to_string(),
                "/tmp/owner-agent.sock".to_string(),
            ),
            ("GIT_CONFIG_COUNT".to_string(), "0".to_string()),
            ("UNRELATED_SECRET".to_string(), "must-not-leak".to_string()),
        ]);
        let cancelled = Arc::new(AtomicBool::new(false));
        let redactor = SecretRedactor::from_secrets(&[]);
        let clock = SystemClock;
        let ctx = FetchContext {
            host: &host,
            mirror: &mirror,
            git_env: &git_env,
            objects_dir: &objects_dir,
            before_bytes: 0,
            budget: RunBudget::start(&clock, Duration::from_secs(5)),
            cancelled: &cancelled,
            sub_path: "vendor/priv",
            safe_url: "ssh://git@github.com/org/priv.git",
            redactor: &redactor,
        };

        assert!(run_bounded_fetch(&ctx, &["fetch"], 1024).is_ok());
        let recorded = fs::read_to_string(&log_path).unwrap();
        assert!(
            recorded.contains("SSH_AUTH_SOCK=/tmp/owner-agent.sock"),
            "{recorded}"
        );
        assert!(recorded.contains("GIT_CONFIG_COUNT=0"), "{recorded}");
        assert!(
            recorded.contains(&format!("HOME={}", host.home.display())),
            "{recorded}"
        );
        assert!(recorded.contains("UNRELATED=\n"), "{recorded}");
    }
}
