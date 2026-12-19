use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use barge_containers::{ContainerFilter, ContainerSpec, Engine, Error, Network, Podman};

#[path = "../src/testing.rs"]
mod testing;

const BUDGET: Duration = Duration::from_secs(20);

#[test]
fn bare_library_renders_and_runs_podman() {
    let podman = Podman::from_process();
    let image = std::env::var("BARGE_TEST_PODMAN_IMAGE")
        .unwrap_or_else(|_| "localhost/barge-run:base".to_string());
    let spec = ContainerSpec {
        image: image.clone(),
        argv: ["/bin/sh", "-c", "printf '%s' \"$BARGE_TEST_VALUE\""]
            .into_iter()
            .map(Into::into)
            .collect(),
        env: BTreeMap::from([("BARGE_TEST_VALUE".into(), "  literal=#value  ".into())]).into(),
        remove_on_exit: true,
        clear_entrypoint: true,
        network: Network::None,
        ..ContainerSpec::default()
    };
    let invocation = podman.run(&spec, BUDGET).unwrap();
    assert_eq!(invocation.program(), "podman");
    let argv: Vec<_> = invocation.arguments().collect();
    assert!(argv
        .windows(2)
        .any(|pair| pair == ["--env-file", "/dev/stdin"]));
    assert!(argv.iter().any(|arg| *arg == "--pull=never"));
    assert!(!argv
        .iter()
        .any(|arg| arg.to_string_lossy().contains("literal=#value")));
    assert!(!format!("{spec:?} {invocation:?}").contains("literal=#value"));

    match podman.version() {
        Err(Error::Io { source, .. }) if source.kind() == io::ErrorKind::NotFound => {
            eprintln!(
                "skipping live run: podman is not installed; install Podman and ensure `podman` is on `PATH`"
            );
            return;
        }
        result => result.expect("read Podman version"),
    }
    match podman.image_exists(&image) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!(
                "skipping live run: local Podman image {image} is not present; build it with `podman build -t {image} packaging/barged/run-image` or set BARGE_TEST_PODMAN_IMAGE to a local image with /bin/sh"
            );
            return;
        }
        // `image_exists` errors on any exit other than 0/1; 125 is Podman's
        // missing-image or inaccessible-local-storage outcome, so this
        // opportunistic live test skips instead of failing unrelated runs.
        Err(Error::Failed { status, .. }) if status.code() == Some(125) => {
            eprintln!(
                "skipping live run: podman exited 125 checking local image {image:?} (missing image or inaccessible local storage); build it with `podman build -t {image} packaging/barged/run-image` or set BARGE_TEST_PODMAN_IMAGE to a local image with /bin/sh"
            );
            return;
        }
        Err(error) => panic!("checking local Podman image {image:?}: {error}"),
    }
    // `image exists` can succeed where rootless container creation cannot
    // (missing newuidmap/newgidmap helpers or unprivileged user
    // namespaces). Probe with a trivial run and skip only when the probe
    // shows that unavailable capability; beyond this point the workload
    // invocation is a hard failure.
    let probe_spec = ContainerSpec {
        image: image.clone(),
        argv: ["/bin/sh", "-c", "true"]
            .into_iter()
            .map(Into::into)
            .collect(),
        remove_on_exit: true,
        clear_entrypoint: true,
        network: Network::None,
        ..ContainerSpec::default()
    };
    let probe = podman
        .run(&probe_spec, BUDGET)
        .expect("render rootless probe")
        .output()
        .expect("run rootless probe");
    if !probe.status.success() {
        let stderr = String::from_utf8_lossy(&probe.stderr);
        if rootless_unavailable(&stderr) {
            eprintln!(
                "skipping live run: rootless podman cannot run containers in this environment: {}; install the uidmap helpers (`newuidmap`/`newgidmap`) and allow unprivileged user namespaces",
                stderr.trim()
            );
            return;
        }
        panic!(
            "rootless probe failed operationally (status={}): {stderr}",
            probe.status
        );
    }
    let output = invocation.output().expect("run local Podman image");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"  literal=#value  ");
}

#[test]
fn workload_environment_is_private_and_control_failures_hide_stderr() {
    let scratch = tempfile::tempdir().unwrap();
    let engine = fake_podman(
        scratch.path(),
        r#"case "$1" in
    run)
        test ! -t 0 && test ! -t 1 && test ! -t 2 || exit 80
        for arg do
            case "$arg" in
                --pull=never) local_only=yes ;;
                *secret-value*|--tty|-t|--interactive|-i) exit 81 ;;
            esac
        done
        test "$local_only" = yes || exit 82
        cat /dev/stdin
        ;;
    ps)
        if IFS= read -r unused; then exit 83; fi
        printf 'secret-value' >&2
        exit 42
        ;;
esac"#,
    )
    .unwrap();
    let spec = ContainerSpec {
        image: "local/test".into(),
        env: BTreeMap::from([("PAYLOAD".into(), "secret-value".into())]).into(),
        ..ContainerSpec::default()
    };
    let output = engine.run(&spec, BUDGET).unwrap().output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"PAYLOAD=secret-value\n");
    let error = engine.list(ContainerFilter::Name("run")).unwrap_err();
    assert!(matches!(error, Error::Failed { status, .. } if status.code() == Some(42)));
    assert!(!format!("{error:?} {error}").contains("secret-value"));

    let invalid = ContainerSpec {
        env: BTreeMap::from([("PAYLOAD".into(), "secret-value\nextra".into())]).into(),
        ..spec
    };
    let error = engine.run(&invalid, BUDGET).unwrap_err();
    assert!(!format!("{error:?} {error}").contains("secret-value"));
}

#[test]
fn deadline_kills_the_client_group() {
    let scratch = tempfile::tempdir().unwrap();
    let engine = fake_podman(
        scratch.path(),
        r#"cd "${0%/*}"
sleep 120 &
echo "$!" > descendant
wait"#,
    )
    .unwrap();
    let start = Instant::now();
    let error = engine.wait("run", Duration::from_secs(1)).unwrap_err();
    assert!(matches!(error, Error::Deadline("podman wait")));
    assert!(start.elapsed() < Duration::from_secs(5));
    let descendant = fs::read_to_string(scratch.path().join("descendant")).unwrap();
    let pid = descendant.trim();
    let until = Instant::now() + Duration::from_secs(2);
    loop {
        let status = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap();
        if status.stdout.is_empty()
            || String::from_utf8_lossy(&status.stdout)
                .trim_start()
                .starts_with('Z')
        {
            break;
        }
        assert!(
            Instant::now() < until,
            "descendant {pid} survived the deadline"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn streaming_client_deadline_closes_output_without_polling() {
    let scratch = tempfile::tempdir().unwrap();
    let engine = fake_podman(scratch.path(), "sleep 120 & wait").unwrap();
    let spec = ContainerSpec {
        image: "local/test".into(),
        ..ContainerSpec::default()
    };
    let mut running = engine
        .run(&spec, Duration::from_secs(1))
        .unwrap()
        .spawn()
        .unwrap();

    let mut stdout = running.take_stdout().unwrap();
    let (finished, receiver) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        finished
            .send(io::copy(&mut stdout, &mut io::sink()))
            .unwrap();
    });
    let result = receiver.recv_timeout(Duration::from_secs(5));
    drop(running);
    reader.join().unwrap();
    assert!(result.unwrap().is_ok());
}

/// Whether `stderr` shows rootless Podman cannot create containers here:
/// the `newuidmap`/`newgidmap` helpers or unprivileged user namespaces are
/// unavailable (`newuidmap: write to uid_map failed`, `newuidmap: Could
/// not set caps`, or a failed user-namespace creation).
fn rootless_unavailable(stderr: &str) -> bool {
    let stderr = stderr.to_lowercase();
    stderr.contains("newuidmap")
        || stderr.contains("uid_map")
        || stderr.contains("user namespace")
        || stderr.contains("could not set caps")
}

fn fake_podman(dir: &Path, body: &str) -> io::Result<Podman> {
    let path = dir.join("podman");
    testing::publish_script(&path, &format!("#!/bin/sh\n{body}\n"), 0o700)?;
    let search_path = std::env::join_paths([dir, Path::new("/bin"), Path::new("/usr/bin")])
        .map_err(io::Error::other)?;
    Ok(Podman::new(dir, &search_path, "test".as_ref()))
}
