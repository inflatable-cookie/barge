//! Spawn, monitor and reap commands shared by batch runs and services.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use barge::run::{RunOutcome, RunStage};
use barge_containers::{Invocation, Running};
use barge_machine::RunOutputStream;

use super::{
    build_container_spec, container_status_dir, container_status_path, end_native_unit, end_run,
    interpret_container_exit, materialize_exec_helper, prepare_exec_helper, stage_helper_env,
    ContainerLauncher, ContainerRun, NativeUnit, REAP_TIMEOUT, TERM_GRACE,
};
use crate::runs::git_credentials::SecretRedactor;
use crate::runs::native_unit;
use crate::runs::registry::RunHandle;
use crate::runs::service::{Service, ServiceCommand};
use crate::runs::{transient, RunBudget, RunWait};
use crate::{Error, SystemClock};

const POLL_INTERVAL: Duration = Duration::from_millis(10);
const POST_KILL_JOIN_GRACE: Duration = Duration::from_millis(500);
const OUTPUT_CHUNK_BYTES: usize = 4096;

/// Spawn `argv` (no shell) in its own process group (or inside the configured
/// podman container), stream stdout/stderr via `on_output`, and enforce
/// `budget` and `cancelled` both while the leader is running and while any
/// descendant in the process group holds stdout/stderr open.
pub(crate) fn run_command<F>(
    checkout_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    budget: Duration,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
    on_output: F,
) -> RunOutcome
where
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    run_command_with_redaction(
        checkout_dir,
        checkout_dir,
        argv,
        env,
        RunBudget::start(&SystemClock, budget),
        cancelled,
        container,
        None,
        None,
        None,
        on_output,
    )
}

/// Like [`run_command`], setting the working directory to `work_dir` (inside
/// `checkout_dir`) and redacting any registered secret values across pipe read
/// boundaries from stdout, stderr and infrastructure failure messages.
#[allow(clippy::too_many_arguments)]
pub(in crate::runs) fn run_command_with_redaction<F>(
    checkout_dir: &Path,
    work_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    budget: RunBudget<'_>,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
    native: Option<&NativeUnit<'_>>,
    redactor: Option<SecretRedactor>,
    service: Option<(&Service, &RunHandle)>,
    on_output: F,
) -> RunOutcome
where
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    let outcome = run_command_inner(
        checkout_dir,
        work_dir,
        argv,
        env,
        budget,
        cancelled,
        container,
        native,
        redactor.clone(),
        service,
        on_output,
    );
    match (outcome, redactor) {
        (RunOutcome::Infrastructure { stage, reason }, Some(redactor)) => {
            RunOutcome::Infrastructure {
                stage,
                reason: redactor.redact_str(&reason),
            }
        }
        (outcome, _) => outcome,
    }
}

#[allow(clippy::too_many_arguments)]
fn run_command_inner<F>(
    checkout_dir: &Path,
    work_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    budget: RunBudget<'_>,
    cancelled: &Arc<AtomicBool>,
    container: Option<&ContainerRun<'_>>,
    native: Option<&NativeUnit<'_>>,
    redactor: Option<SecretRedactor>,
    service: Option<(&Service, &RunHandle)>,
    on_output: F,
) -> RunOutcome
where
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    let Some((program, args)) = argv.split_first() else {
        return RunOutcome::Infrastructure {
            stage: RunStage::Running,
            reason: "command argv must not be empty".to_string(),
        };
    };

    // Invocation also enforces a wall-clock deadline. With a manual clock, the
    // run's budget checks own expiry and the invocation must stay live until then.
    let transport_timeout = |grace| {
        if budget.clock.uses_realtime_run_watchdog() {
            budget.limit.saturating_add(grace)
        } else {
            Duration::MAX
        }
    };
    let mut service = ServiceCommand::new(service, container.is_some());
    let end = |child: &mut Running, outcome: RunOutcome| match (container, native) {
        (_, Some(unit)) => end_native_unit(unit, child, outcome),
        (container, None) => end_run(container, child, outcome),
    };
    let (mut status_channel, invocation, spawn_label) = match (container, native) {
        (Some(spec), _) => {
            let dir = container_status_dir(spec.build_root);
            if let Err(error) = fs::create_dir_all(&dir) {
                return RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: format!(
                        "cannot create container status dir {}: {error}",
                        dir.display()
                    ),
                };
            }
            let status_path = container_status_path(spec.build_root, &spec.name);
            let _ = fs::remove_file(&status_path);
            let status_file = match create_status_file(&status_path) {
                Ok(file) => file,
                Err(error) => {
                    return RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: format!(
                            "cannot open container status file {}: {error}",
                            status_path.display()
                        ),
                    };
                }
            };
            let helper_path = match prepare_exec_helper(spec) {
                Ok(path) => path,
                Err(error) => {
                    let _ = fs::remove_file(&status_path);
                    return RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: error.to_string(),
                    };
                }
            };
            let prepared = build_container_spec(
                spec,
                &helper_path,
                &status_path,
                checkout_dir,
                work_dir,
                argv,
                env,
            )
            .and_then(|(container, helper_env)| {
                let input = (!helper_env.is_empty())
                    .then(|| stage_helper_env(&helper_env))
                    .transpose()
                    .map_err(|error| {
                        Error::new(format!("cannot stage helper environment: {error}"))
                    })?;
                // Barged stops and verifies the container before killing its client.
                let timeout = transport_timeout(REAP_TIMEOUT);
                let engine = transient::engine(spec.host_env);
                service
                    .container_invocation(&engine, container, timeout, input)
                    .map_err(|error| Error::new(error.to_string()))
            });
            let invocation = match prepared {
                Ok(invocation) => invocation,
                Err(error) => {
                    let _ = fs::remove_file(&status_path);
                    return RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: error.to_string(),
                    };
                }
            };
            (Some((status_file, status_path)), invocation, "podman")
        }
        (None, Some(unit)) => {
            let mut run_env = env.clone();
            if let Err(outcome) = service.prepare_env(&mut run_env) {
                return outcome;
            }
            match native_launch(
                unit,
                work_dir,
                argv,
                &run_env,
                transport_timeout(REAP_TIMEOUT),
            ) {
                Ok((status_file, status_path, invocation)) => {
                    service.native_status(status_path.clone());
                    (Some((status_file, status_path)), invocation, "systemd-run")
                }
                Err(reason) => {
                    return RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason,
                    };
                }
            }
        }
        (None, None) => {
            let mut run_env = env.clone();
            if let Err(outcome) = service.prepare_env(&mut run_env) {
                return outcome;
            }
            let mut cmd = Command::new(program);
            cmd.args(args)
                .current_dir(work_dir)
                .env_clear()
                .envs(&run_env);
            (
                None,
                Invocation::new(cmd, "run command", transport_timeout(TERM_GRACE)),
                program.as_str(),
            )
        }
    };

    let mut child = match service.spawn(invocation, cancelled, spawn_label) {
        Ok(child) => child,
        Err(outcome) => {
            if let Some((_, path)) = &status_channel {
                let _ = fs::remove_file(path);
            }
            return outcome;
        }
    };

    let remaining_readers = Arc::new(AtomicUsize::new(0));
    let on_output = Arc::new(on_output);
    let stdout_thread = child.take_stdout().map(|pipe| {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_pipe_reader(
            pipe,
            RunOutputStream::Stdout,
            Arc::clone(&on_output),
            Arc::clone(&remaining_readers),
            redactor.clone(),
        )
    });
    let stderr_thread = child.take_stderr().map(|pipe| {
        remaining_readers.fetch_add(1, Ordering::SeqCst);
        spawn_pipe_reader(
            pipe,
            RunOutputStream::Stderr,
            Arc::clone(&on_output),
            Arc::clone(&remaining_readers),
            redactor,
        )
    });

    // The subprocess budget starts after spawn and pipe setup.
    let budget = RunBudget::start(budget.clock, budget.limit);
    service.started(&child);
    let mut outcome = loop {
        if cancelled.load(Ordering::SeqCst) {
            break end(&mut child, RunOutcome::Cancelled);
        }
        if budget.remaining().is_zero() {
            break end(&mut child, RunOutcome::BudgetExpired);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if let Some((file, path)) = status_channel.as_mut() {
                    let exit = interpret_container_exit(
                        file,
                        path,
                        status,
                        if native.is_some()
                            || container.is_some_and(|spec| spec.host_env.transient_units)
                        {
                            ContainerLauncher::TransientSystemdUnit
                        } else {
                            ContainerLauncher::DirectPodman
                        },
                    );
                    // A service that ends before it owns its listeners failed to
                    // start, whatever its exit status says. The same check runs
                    // below for runs without a status channel.
                    let early = matches!(
                        exit,
                        RunOutcome::Exited { .. } | RunOutcome::Signalled { .. }
                    );
                    match service.startup_failure(status).filter(|_| early) {
                        Some(reason) => {
                            break end(
                                &mut child,
                                RunOutcome::Infrastructure {
                                    stage: RunStage::Running,
                                    reason,
                                },
                            );
                        }
                        None => break exit,
                    }
                }
                if let Some(reason) = service.startup_failure(status) {
                    break end(
                        &mut child,
                        RunOutcome::Infrastructure {
                            stage: RunStage::Running,
                            reason,
                        },
                    );
                }
                if let Some(code) = status.code() {
                    break RunOutcome::Exited { code };
                }
                if let Some(signal) = status.signal() {
                    break RunOutcome::Signalled { signal };
                }
                break RunOutcome::Infrastructure {
                    stage: RunStage::Running,
                    reason: format!("process ended with unknown status {status}"),
                };
            }
            Ok(None) => {
                if let Err(reason) = service.poll(container, budget.clock) {
                    break end(
                        &mut child,
                        RunOutcome::Infrastructure {
                            stage: RunStage::Running,
                            reason,
                        },
                    );
                }
                budget
                    .clock
                    .wait_for_run(RunWait::Child, service.poll_interval(POLL_INTERVAL));
            }
            Err(error) => {
                break end(
                    &mut child,
                    RunOutcome::Infrastructure {
                        stage: RunStage::Running,
                        reason: format!("cannot wait on child process: {error}"),
                    },
                );
            }
        }
    };

    // Wait for stdout/stderr readers to reach EOF while continuing to enforce
    // budget and cancellation. A background descendant in the process group
    // that inherited stdout/stderr keeps the pipes open until it exits or the
    // group is killed.
    service.leader_exited(container, &mut child, &outcome, TERM_GRACE);
    if matches!(
        outcome,
        RunOutcome::Exited { .. } | RunOutcome::Signalled { .. }
    ) {
        while remaining_readers.load(Ordering::SeqCst) > 0 {
            if cancelled.load(Ordering::SeqCst) {
                outcome = end(&mut child, RunOutcome::Cancelled);
                break;
            }
            if budget.remaining().is_zero() {
                outcome = end(&mut child, RunOutcome::BudgetExpired);
                break;
            }
            budget.clock.wait_for_run(RunWait::Output, POLL_INTERVAL);
        }
    }

    // Ensure no silent straggler in the process group outlives the run.
    child.kill_group();

    // Wait briefly for the reader threads to observe EOF after SIGKILL.
    let join_deadline = Instant::now() + POST_KILL_JOIN_GRACE;
    while remaining_readers.load(Ordering::SeqCst) > 0 && Instant::now() < join_deadline {
        thread::sleep(POLL_INTERVAL);
    }
    if remaining_readers.load(Ordering::SeqCst) == 0 {
        if let Some(handle) = stdout_thread {
            let _ = handle.join();
        }
        if let Some(handle) = stderr_thread {
            let _ = handle.join();
        }
    }
    if let Some((_, path)) = &status_channel {
        let _ = fs::remove_file(path);
    }
    outcome
}

/// Stage the exec helper and the exit-status file for a native command, and
/// build its invocation in a transient unit. Any failure leaves no status file.
fn native_launch(
    unit: &NativeUnit<'_>,
    work_dir: &Path,
    argv: &[String],
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> std::result::Result<(File, PathBuf, Invocation), String> {
    let status_path = container_status_path(unit.build_root, &unit.name);
    let _ = fs::remove_file(&status_path);
    fs::create_dir_all(container_status_dir(unit.build_root))
        .map_err(|error| format!("cannot create run status dir: {error}"))?;
    let helper = materialize_exec_helper(unit.build_root, unit.exec_helper)
        .map_err(|error| error.to_string())?;
    let status_file = create_status_file(&status_path).map_err(|error| {
        format!(
            "cannot open run status file {}: {error}",
            status_path.display()
        )
    })?;
    let invocation = native_unit::invocation(
        unit.host_env,
        unit.runtime_dir,
        unit.registry_dir,
        unit.private,
        &unit.extra_hidden,
        &unit.read_only_paths,
        &unit.name,
        work_dir,
        &helper,
        &status_path,
        argv,
        env,
        &unit.landlock,
        timeout,
    )
    .map_err(|error| {
        let _ = fs::remove_file(&status_path);
        error.to_string()
    })?;
    Ok((status_file, status_path, invocation))
}

/// Create the exit-status file the helper writes, owner-only and exclusive.
fn create_status_file(path: &Path) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

fn spawn_pipe_reader<R, F>(
    mut pipe: R,
    stream: RunOutputStream,
    on_output: Arc<F>,
    remaining: Arc<AtomicUsize>,
    redactor: Option<SecretRedactor>,
) -> thread::JoinHandle<()>
where
    R: Read + Send + 'static,
    F: Fn(RunOutputStream, Vec<u8>) + Send + Sync + 'static,
{
    thread::spawn(move || {
        let mut buf = [0_u8; OUTPUT_CHUNK_BYTES];
        let mut scrubber = redactor.map(|r| r.stream());
        loop {
            match pipe.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let chunk = match scrubber.as_mut() {
                        Some(scrubber) => scrubber.push(&buf[..n]),
                        None => buf[..n].to_vec(),
                    };
                    if !chunk.is_empty() {
                        on_output(stream, chunk);
                    }
                }
            }
        }
        if let Some(scrubber) = scrubber {
            let tail = scrubber.finish();
            if !tail.is_empty() {
                on_output(stream, tail);
            }
        }
        remaining.fetch_sub(1, Ordering::SeqCst);
    })
}
