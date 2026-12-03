use std::collections::BTreeMap;
use std::os::unix::fs::symlink;

use super::*;

#[derive(Default)]
struct Fake {
    starts: BTreeMap<libc::pid_t, ProcessStart>,
    commands: BTreeMap<libc::pid_t, ProcessCommand>,
    reuse_after_command: Option<libc::pid_t>,
    replace_pidfile: Option<PathBuf>,
    exit_on_signal: Option<libc::pid_t>,
    fail_signal: Option<libc::pid_t>,
    unknown: Option<libc::pid_t>,
    signalled: Vec<libc::pid_t>,
}

impl Processes for Fake {
    fn start_time(&mut self, pid: libc::pid_t) -> io::Result<Option<ProcessStart>> {
        if self.unknown == Some(pid) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(self.starts.get(&pid).copied())
    }

    fn command(&mut self, pid: libc::pid_t) -> io::Result<ProcessCommand> {
        if self.reuse_after_command == Some(pid) {
            self.starts.insert(pid, Duration::from_secs(2));
        }
        if let Some(path) = self.replace_pidfile.take() {
            // Keep the old inode alive so the name cannot resolve to it again.
            fs::rename(&path, path.with_extension("old"))?;
            fs::write(path, pid.to_string())?;
        }
        let command = self
            .commands
            .get(&pid)
            .ok_or(io::ErrorKind::PermissionDenied)?;
        Ok(ProcessCommand {
            executable: command.executable.clone(),
            args: command.args.clone(),
        })
    }

    fn kill(&mut self, pid: libc::pid_t) -> io::Result<bool> {
        if self.fail_signal == Some(pid) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.starts.remove(&pid);
        if self.exit_on_signal == Some(pid) {
            return Ok(false);
        }
        self.signalled.push(pid);
        Ok(true)
    }
}

fn add(fake: &mut Fake, dir: &Path, name: &str, pid: libc::pid_t) {
    fs::write(dir.join(name), pid.to_string()).unwrap();
    fake.starts.insert(pid, Duration::from_secs(1));
    let executable = PathBuf::from("/opt/bin/limactl");
    fake.commands.insert(
        pid,
        ProcessCommand {
            args: vec![
                executable.clone().into_os_string(),
                "hostagent".into(),
                "--pidfile".into(),
                dir.join("ha.pid").into_os_string(),
                "--socket".into(),
                dir.join("ha.sock").into_os_string(),
            ],
            executable,
        },
    );
}

#[test]
fn owned_pidfiles_signal_only_verified_hostagents() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    add(&mut fake, dir.path(), "ha.pid", 40);
    add(&mut fake, dir.path(), "vz.pid", 41);
    fake.commands
        .get_mut(&41)
        .unwrap()
        .args
        .insert(1, "--debug".into());
    let steps = cleanup(&mut fake, dir.path(), false).unwrap();
    assert_eq!(fake.signalled, [40, 41]);
    assert_eq!(steps, ["ha.pid: PID 40 stopped", "vz.pid: PID 41 stopped"]);
}

#[test]
fn reused_or_changed_pid_is_never_signalled() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    add(&mut fake, dir.path(), "ha.pid", 40);
    add(&mut fake, dir.path(), "vz.pid", 41);
    // The old pidfile now points at a later unrelated process. The second
    // PID changes between the initial identity check and the signal recheck.
    fake.starts.insert(40, Duration::from_secs(u64::MAX));
    fake.commands.get_mut(&40).unwrap().executable = "/bin/sh".into();
    fake.reuse_after_command = Some(41);
    let error = cleanup(&mut fake, dir.path(), false).unwrap_err();
    assert!(fake.signalled.is_empty());
    assert!(
        error.contains("started after") && error.contains("identity changed"),
        "{error}"
    );
}

#[test]
fn foreign_shell_ssh_and_similar_profiles_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    add(&mut fake, dir.path(), "ha.pid", 40);
    let previous = fake.commands.remove(&40).unwrap();
    let other_profile = dir.path().with_extension("other").join("ha.pid");
    for (index, replacement) in [
        (1, OsString::from("shell")),
        (0, OsString::from("ssh")),
        (3, other_profile.into_os_string()),
        (5, dir.path().join("other.sock").into_os_string()),
    ] {
        let mut args = previous.args.clone();
        args[index] = replacement;
        fake.commands.insert(
            40,
            ProcessCommand {
                executable: previous.executable.clone(),
                args,
            },
        );
        let error = cleanup(&mut fake, dir.path(), false).unwrap_err();
        assert!(error.contains("does not belong"), "{error}");
        assert!(fake.signalled.is_empty());
    }
    // Even a matching argv[0] is insufficient when the kernel records a
    // different executable or a later flag overrides the expected socket.
    let mut overridden = previous.args.clone();
    overridden.push("--socket=other.sock".into());
    assert!(!owns_hostagent(
        &ProcessCommand {
            executable: previous.executable,
            args: overridden
        },
        dir.path()
    ));
    assert!(!owns_hostagent(
        &ProcessCommand {
            executable: "/usr/bin/ssh".into(),
            args: previous.args
        },
        dir.path()
    ));
}

#[test]
fn missing_and_invalid_evidence_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    assert!(cleanup(&mut fake, dir.path(), false).is_err());
    assert!(cleanup(&mut fake, dir.path(), true).unwrap().is_empty());
    for invalid in [
        "invalid".to_owned(),
        "1".to_owned(),
        format!("40{}", " ".repeat(64)),
    ] {
        fs::write(dir.path().join("ha.pid"), invalid).unwrap();
        assert!(cleanup(&mut fake, dir.path(), false).is_err());
    }
    add(&mut fake, dir.path(), "ha.pid", 40);
    fake.commands.clear();
    assert!(cleanup(&mut fake, dir.path(), false)
        .unwrap_err()
        .contains("arguments unavailable"));
    fake.unknown = Some(40);
    assert!(cleanup(&mut fake, dir.path(), false)
        .unwrap_err()
        .contains("identity unavailable"));
    assert!(fake.signalled.is_empty());
}

#[test]
fn cleanup_reports_partial_missing_and_exited_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    add(&mut fake, dir.path(), "ha.pid", 40);
    add(&mut fake, dir.path(), "vz.pid", 41);
    fake.fail_signal = Some(41);
    let error = cleanup(&mut fake, dir.path(), false).unwrap_err();
    assert_eq!(fake.signalled, [40]);
    assert!(
        error.starts_with("ha.pid: PID 40 stopped\nvz.pid: PID 41 refused:"),
        "{error}"
    );
    fake.fail_signal = None;
    fake.exit_on_signal = Some(41);
    assert_eq!(
        cleanup(&mut fake, dir.path(), false).unwrap(),
        [
            "ha.pid: PID 40 already exited",
            "vz.pid: PID 41 exited before signalling",
        ]
    );

    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    add(&mut fake, dir.path(), "ha.pid", 40);
    let error = cleanup(&mut fake, dir.path(), false).unwrap_err();
    assert_eq!(fake.signalled, [40]);
    assert_eq!(
        error,
        "ha.pid: PID 40 stopped\nmissing profile pidfile(s): vz.pid"
    );
}

#[test]
fn interactive_refusal_names_manual_force_stop_and_verification() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    let error = terminate(
        &mut fake,
        dir.path(),
        "dev",
        false,
        ColimaAdviceMode::Interactive,
        "Barge",
    )
    .unwrap_err();
    assert_eq!(error, "missing profile pidfile(s): ha.pid, vz.pid\nVerify profile pidfile ownership before manually running `colima stop -p dev --force`; this stops every container on the shared profile. Barge did not run it. External limactl shell and SSH processes are not signalled.");
    assert!(fake.signalled.is_empty());
}

#[test]
fn automated_refusal_omits_force_stop_advice() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    let error = terminate(
        &mut fake,
        dir.path(),
        "dev",
        false,
        ColimaAdviceMode::Automated,
        "Barge",
    )
    .unwrap_err();
    assert!(error.contains("report the degraded profile to the host operator"));
    assert!(!error.contains("colima stop"));
}

#[test]
fn symlink_and_replaced_pidfile_never_authorize_a_signal() {
    let dir = tempfile::tempdir().unwrap();
    let mut fake = Fake::default();
    add(&mut fake, dir.path(), "ha.pid", 40);
    let path = dir.path().join("ha.pid");
    let target = dir.path().join("real.pid");
    fs::rename(&path, &target).unwrap();
    symlink(&target, &path).unwrap();
    assert!(cleanup(&mut fake, dir.path(), true)
        .unwrap_err()
        .contains("cannot open pidfile"));
    assert!(fake.signalled.is_empty());

    fs::remove_file(&path).unwrap();
    fs::rename(target, &path).unwrap();
    fake.replace_pidfile = Some(path);
    assert!(cleanup(&mut fake, dir.path(), true)
        .unwrap_err()
        .contains("pidfile changed"));
    assert!(fake.signalled.is_empty());
}
