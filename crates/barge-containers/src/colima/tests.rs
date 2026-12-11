#[cfg(target_os = "macos")]
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::command::{configure_colima_start, start_directory};
use super::config::{colima_profile_mounts_in_config, upsert_platform_overrides};
use super::{
    classify_colima_observation, classify_colima_profile_state, colima_home_from,
    colima_profile_creation_notice, colima_profile_recreated_notice, colima_profile_start_notice,
    colima_status_command, colima_stop_command, parse_colima_running, Colima, ColimaObservation,
    ColimaProfileMount, ColimaProfileState, GibRange, ManagedColimaProfileDrift, ManagedProfile,
};

const GIB: u64 = 1024 * 1024 * 1024;

/// A development profile: memory a quarter of host RAM within 4..=32 GiB, swap
/// within 4..=16 GiB, and a 300 GiB disk for a new profile.
fn dev_profile() -> ManagedProfile {
    ManagedProfile {
        name: "dev".to_owned(),
        cpu: None,
        memory_gib: GibRange::new(4, 32),
        swap_gib: GibRange::new(4, 16),
        default_disk_gib: 300,
        configured_disk_gib: None,
        swap_marker: "# managed-swap".to_owned(),
        mounts: None,
    }
}

/// A build profile: 4 vCPUs and 8 GiB RAM whatever the host, and a 100 GiB
/// disk for a new profile.
fn build_profile() -> ManagedProfile {
    ManagedProfile {
        name: "build".to_owned(),
        cpu: Some(4),
        memory_gib: GibRange::new(8, 8),
        swap_gib: GibRange::new(8, 8),
        default_disk_gib: 100,
        configured_disk_gib: None,
        swap_marker: "# managed-swap".to_owned(),
        mounts: None,
    }
}

/// Both fixture profiles on a host with `host_gib` of RAM, with the DNS servers
/// the fixtures use.
fn handle(home: impl Into<PathBuf>, runtime: &str, host_gib: u64) -> Colima {
    Colima::new(home, runtime)
        .with_dns(["1.1.1.1", "8.8.8.8"])
        .with_host_memory_bytes(host_gib * GIB)
        .with_managed(dev_profile())
        .and_then(|colima| colima.with_managed(build_profile()))
        .expect("fixture profiles")
}

#[cfg(target_os = "macos")]
fn parse_yaml(text: &str) -> serde_yaml::Value {
    serde_yaml::from_str::<serde_yaml::Value>(text).expect("yaml")
}

fn yaml_key(name: &str) -> serde_yaml::Value {
    serde_yaml::Value::String(name.to_owned())
}

#[test]
fn parse_colima_running_states_share_one_table() {
    for (stdout, stderr, expected) in [
        ("INFO[0000] colima is running\n", "", true),
        ("", "colima is running", true),
        ("RUNNING", "", true),
        ("", "", false),
        ("colima is stopped", "", false),
        (
            "",
            r#"time="2026-04-20T23:15:01+01:00" level=fatal msg="colima is not running""#,
            false,
        ),
        ("error: not found", "profile does not exist", false),
    ] {
        assert_eq!(
            parse_colima_running(stdout, stderr),
            expected,
            "stdout={stdout:?} stderr={stderr:?}"
        );
    }
}

#[test]
fn colima_profile_health_keeps_running_unreachable_distinct() {
    use ColimaProfileState::*;

    for (list_ok, status, status_ok, ssh_ok, expected) in [
        (true, Some("Running"), true, Some(true), RunningReachable),
        (true, Some("Running"), false, None, RunningUnreachable),
        (true, Some("Running"), true, Some(false), RunningUnreachable),
        (true, Some("Stopped"), false, None, Stopped),
        (true, None, false, None, Missing),
        (false, None, false, None, DaemonDown),
    ] {
        assert_eq!(
            classify_colima_profile_state(list_ok, status, status_ok, ssh_ok),
            expected
        );
    }
}

#[test]
fn classify_colima_observation_keeps_running_stopped_and_unavailable_apart() {
    assert_eq!(
        classify_colima_observation(true, "INFO[0000] colima is running\n", ""),
        ColimaObservation::Running
    );
    assert_eq!(
        classify_colima_observation(true, "colima is not running\n", ""),
        ColimaObservation::Stopped
    );
    assert_eq!(
        classify_colima_observation(true, "Stopped\n", ""),
        ColimaObservation::Stopped
    );
    assert_eq!(
        classify_colima_observation(true, "", ""),
        ColimaObservation::Stopped
    );
    assert_eq!(
        classify_colima_observation(false, "error: not found", "profile does not exist"),
        ColimaObservation::Stopped
    );
    assert_eq!(
        classify_colima_observation(false, "", "error retrieving current runtime: empty value\n"),
        ColimaObservation::Unavailable
    );
    assert_eq!(
        classify_colima_observation(true, "garbled-observation-xyz\n", ""),
        ColimaObservation::Unavailable
    );
    assert_eq!(
        classify_colima_observation(false, "", ""),
        ColimaObservation::Unavailable
    );
}

/// The argv each Colima operation runs.
#[test]
fn colima_command_cases() {
    let home = tempfile::tempdir().expect("tempdir");
    let colima = handle(home.path(), "containerd", 128);
    let cases: [(&str, super::CommandSpec, &[&str], bool); 3] = [
        (
            "status",
            colima_status_command("myprofile"),
            &["myprofile"],
            true,
        ),
        (
            "start",
            colima.start_command("myprofile", None),
            &["myprofile", "--dns", "1.1.1.1", "8.8.8.8"],
            false,
        ),
        (
            "stop",
            colima_stop_command("myprofile"),
            &["stop", "myprofile"],
            false,
        ),
    ];
    for (name, command, args, allow_failure) in cases {
        assert_eq!(command.program, "colima", "{name}");
        for arg in args {
            assert!(
                command.args.contains(&(*arg).to_owned()),
                "{name}: missing {arg} in {:?}",
                command.args
            );
        }
        assert_eq!(command.allow_failure, allow_failure, "{name}");
    }

    #[cfg(target_os = "macos")]
    {
        let invocation = colima
            .start_invocation("myprofile", None, Duration::from_secs(1))
            .expect("macOS start invocation");
        assert_eq!(invocation.program(), OsStr::new("colima"));
    }
    #[cfg(not(target_os = "macos"))]
    {
        assert!(matches!(
            colima.start_invocation("myprofile", None, Duration::from_secs(1)),
            Err(super::ColimaError::UnsupportedPlatform {
                operation: "colima start"
            })
        ));
    }
}

#[test]
fn colima_start_command_selects_runtime_and_managed_resources() {
    let home = tempfile::tempdir().expect("tempdir");
    // The runtime is the caller's choice, and the managed resources do not change with it.
    let containerd = handle(home.path(), "containerd", 128).start_command("dev", None);
    assert_eq!(containerd.program, "colima");
    assert_eq!(
        containerd.args,
        [
            "start",
            "--profile",
            "dev",
            "--runtime",
            "containerd",
            "--ssh-agent",
            "--memory",
            "32",
            "--mount-inotify=false",
            "--dns",
            "1.1.1.1",
            "--dns",
            "8.8.8.8",
        ]
    );

    let docker = handle(home.path(), "docker", 128).start_command("dev", None);
    assert_eq!(
        docker.args,
        [
            "start",
            "--profile",
            "dev",
            "--runtime",
            "docker",
            "--ssh-agent",
            "--memory",
            "32",
            "--mount-inotify=false",
            "--dns",
            "1.1.1.1",
            "--dns",
            "8.8.8.8",
        ]
    );
}

#[test]
fn colima_start_command_forwards_host_ssh_agent() {
    let home = tempfile::tempdir().expect("tempdir");
    let command = handle(home.path(), "containerd", 128).start_command("anyprofile", None);
    assert!(
        command.args.contains(&"--ssh-agent".to_owned()),
        "colima start must include --ssh-agent so /run/host-services/ssh-auth.sock is forwarded into the VM for workspace agent-socket bind mounts; args={:?}",
        command.args
    );
}

/// The macOS-only Colima flags: a VM needs an explicit architecture and VM
/// type there, and Linux has neither flag.
#[test]
fn colima_platform_override_cases() {
    let cases: [(&str, &[&[&str]]); 2] = [
        ("macos", &[&["--arch", "aarch64"], &["--vm-type", "vz"]]),
        ("linux", &[]),
    ];
    for (platform, expected_flags) in cases {
        let mut args = vec!["start".to_owned()];
        super::command::append_platform_overrides(&mut args, platform, Some("aarch64"), Some("vz"));
        for flag in expected_flags {
            assert!(
                args.windows(flag.len()).any(|window| window == *flag),
                "{platform}: missing {flag:?} in {args:?}"
            );
        }
        for absent in ["--arch", "--vm-type"] {
            let should_be_absent = !expected_flags
                .iter()
                .any(|flag| flag.first() == Some(&absent));
            assert_eq!(
                !args.iter().any(|value| value == absent),
                should_be_absent,
                "{platform}: {absent} in {args:?}"
            );
        }
    }
}

/// The development profile follows host memory and takes its configured or
/// explicit disk.
#[test]
fn managed_colima_profile_resource_cases() {
    struct Case {
        name: &'static str,
        host_gib: u64,
        configured_disk_gib: Option<u64>,
        explicit_disk_gib: Option<u64>,
        /// The memory and swap the host size derives, for the rows that pin them.
        memory_gib: Option<u64>,
        swap_gib: Option<u64>,
        disk_gib: u64,
    }
    let cases = [
        Case {
            name: "a 16 GiB host",
            host_gib: 16,
            configured_disk_gib: None,
            explicit_disk_gib: None,
            memory_gib: Some(4),
            swap_gib: Some(4),
            disk_gib: 300,
        },
        Case {
            name: "a 128 GiB host",
            host_gib: 128,
            configured_disk_gib: None,
            explicit_disk_gib: None,
            memory_gib: Some(32),
            swap_gib: Some(16),
            disk_gib: 300,
        },
        Case {
            name: "a configured disk target",
            host_gib: 64,
            configured_disk_gib: Some(180),
            explicit_disk_gib: None,
            memory_gib: None,
            swap_gib: None,
            disk_gib: 180,
        },
        Case {
            name: "an explicit disk override",
            host_gib: 64,
            configured_disk_gib: None,
            explicit_disk_gib: Some(220),
            memory_gib: None,
            swap_gib: None,
            disk_gib: 220,
        },
    ];
    for case in cases {
        let mut dev = dev_profile();
        dev.configured_disk_gib = case.configured_disk_gib;
        let colima = Colima::new("/unused-home", "containerd")
            .with_host_memory_bytes(case.host_gib * GIB)
            .with_managed(dev)
            .expect("dev profile");
        let resources = colima
            .resources("dev", case.explicit_disk_gib)
            .expect("managed resources");
        if let Some(memory_gib) = case.memory_gib {
            assert_eq!(resources.memory_gib, memory_gib, "{}", case.name);
        }
        if let Some(swap_gib) = case.swap_gib {
            assert_eq!(resources.swap_gib, swap_gib, "{}", case.name);
        }
        assert_eq!(resources.disk_gib, case.disk_gib, "{}", case.name);
    }
}

#[test]
fn release_builder_plan_is_fixed_across_host_memory_sizes() {
    for host_gib in [8, 64, 128] {
        let colima = handle("/unused-home", "containerd", host_gib);
        let resources = colima.resources("build", None).expect("build profile plan");
        assert_eq!(resources.memory_gib, 8, "{host_gib}GiB host");
        assert_eq!(resources.swap_gib, 8, "{host_gib}GiB host");
        assert_eq!(resources.disk_gib, 100, "{host_gib}GiB host");
    }
    let colima = handle("/unused-home", "containerd", 128);
    let command = colima.start_command("build", None);
    assert!(command.args.windows(2).any(|args| args == ["--cpu", "4"]));
    assert!(command
        .args
        .windows(2)
        .any(|args| args == ["--memory", "8"]));
    assert!(!command.args.iter().any(|arg| arg == "--disk"));
    assert!(colima.resources("unmanaged", None).is_none());
}

#[test]
fn colima_start_passes_disk_only_for_an_explicit_target() {
    let colima = handle("/unused-home", "containerd", 128);
    let ordinary_start = colima.start_command("dev", None);
    assert!(!ordinary_start.args.iter().any(|arg| arg == "--disk"));

    let explicit_resize = colima.start_command("dev", Some(220));
    assert!(explicit_resize
        .args
        .windows(2)
        .any(|args| args == ["--disk", "220"]));
}

#[cfg(target_os = "macos")]
#[test]
fn prepare_managed_colima_profile_writes_memory_and_swap_provision() {
    let temp = tempfile::tempdir().expect("tempdir");
    handle(temp.path(), "containerd", 128)
        .prepare("dev", None)
        .expect("prepare profile");

    let rendered =
        fs::read_to_string(temp.path().join("dev/colima.yaml")).expect("read colima config");
    let parsed = parse_yaml(&rendered);
    let root = parsed.as_mapping().expect("yaml mapping");
    assert_eq!(
        root.get(yaml_key("memory"))
            .and_then(serde_yaml::Value::as_u64),
        Some(32)
    );
    assert_eq!(
        root.get(yaml_key("disk"))
            .and_then(serde_yaml::Value::as_u64),
        Some(300)
    );
    let provision = root
        .get(yaml_key("provision"))
        .and_then(serde_yaml::Value::as_sequence)
        .expect("provision sequence");
    let entry = provision
        .iter()
        .find_map(serde_yaml::Value::as_mapping)
        .expect("provision entry");
    assert_eq!(
        entry
            .get(yaml_key("mode"))
            .and_then(serde_yaml::Value::as_str),
        Some("after-boot")
    );
    let script = entry
        .get(yaml_key("script"))
        .and_then(serde_yaml::Value::as_str)
        .expect("script");
    assert!(script.contains("# managed-swap"));
    assert!(script.contains("swap_gib=16"));
    assert!(script.contains("sudo -n sh -eu"));
    assert!(script.contains("swapon /swapfile\n"));
    assert!(!script.contains("swapon /swapfile 2>/dev/null || true"));
}

#[cfg(target_os = "macos")]
#[test]
fn preparing_existing_profiles_never_changes_their_disk() {
    let temp = tempfile::tempdir().expect("tempdir");
    let colima = handle(temp.path(), "containerd", 128);
    for (profile, existing_disk) in [("dev", 175), ("build", 150)] {
        let directory = temp.path().join(profile);
        fs::create_dir_all(&directory).expect("create fake profile");
        fs::write(
            directory.join("colima.yaml"),
            format!("disk: {existing_disk}\nmemory: 2\n"),
        )
        .expect("write fake profile config");

        colima.prepare(profile, None).expect("prepare fake profile");

        let rendered = fs::read_to_string(directory.join("colima.yaml")).expect("read config");
        let parsed = parse_yaml(&rendered);
        assert_eq!(
            parsed
                .as_mapping()
                .expect("yaml mapping")
                .get(yaml_key("disk"))
                .and_then(serde_yaml::Value::as_u64),
            Some(existing_disk),
            "profile {profile}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn new_release_profile_gets_the_modest_plan_disk() {
    let temp = tempfile::tempdir().expect("tempdir");
    handle(temp.path(), "containerd", 128)
        .prepare("build", None)
        .expect("prepare new profile");

    let rendered =
        fs::read_to_string(temp.path().join("build/colima.yaml")).expect("read generated config");
    let parsed = parse_yaml(&rendered);
    assert_eq!(
        parsed
            .as_mapping()
            .expect("yaml mapping")
            .get(yaml_key("disk"))
            .and_then(serde_yaml::Value::as_u64),
        Some(100)
    );
    assert_eq!(
        parsed
            .as_mapping()
            .expect("yaml mapping")
            .get(yaml_key("cpu"))
            .and_then(serde_yaml::Value::as_u64),
        Some(4)
    );
}

#[test]
fn prepare_managed_colima_profile_writes_macos_arch_and_vm_type_overrides() {
    let mut root = serde_yaml::Mapping::new();
    upsert_platform_overrides(&mut root, "macos", Some("aarch64"), Some("vz"));

    assert_eq!(
        root.get(yaml_key("arch"))
            .and_then(serde_yaml::Value::as_str),
        Some("aarch64")
    );
    assert_eq!(
        root.get(yaml_key("vmType"))
            .and_then(serde_yaml::Value::as_str),
        Some("vz")
    );

    let mut linux = serde_yaml::Mapping::new();
    upsert_platform_overrides(&mut linux, "linux", Some("aarch64"), Some("vz"));
    assert!(linux.is_empty(), "non-macOS hosts write no platform keys");
}

#[test]
fn managed_drift_reads_a_disabled_forward_agent() {
    let colima = handle("/unused-home", "containerd", 128);
    assert_eq!(
        colima.drift_in_config("dev", Some("forwardAgent: false\n")),
        Some(ManagedColimaProfileDrift::SshAgentForwardingDisabled)
    );
    assert_eq!(
        colima.drift_in_config("dev", Some("sshAgent: false\n")),
        Some(ManagedColimaProfileDrift::SshAgentForwardingDisabled)
    );
}

#[test]
fn below_plan_running_release_profile_gets_deliberate_restart_advisory() {
    let colima = handle("/unused-home", "containerd", 16);
    let drift = colima
        .drift_in_config("build", Some("memory: 2\n"))
        .expect("undersized build profile");
    assert_eq!(
        drift,
        ManagedColimaProfileDrift::MemoryBelowPlan {
            actual_gib: 2,
            planned_gib: 8,
        }
    );
    let advisory = drift.warning("build");
    assert!(advisory.contains("running with 2GiB RAM"));
    assert!(advisory.contains("requires 8GiB"));
    assert!(advisory.contains("colima restart build"));
}

#[test]
fn managed_drift_leaves_a_configured_or_unknown_profile_alone() {
    let colima = handle("/unused-home", "containerd", 128);
    assert_eq!(
        colima.drift_in_config("dev", Some("forwardAgent: true\nmemory: 32\n")),
        None
    );
    // A key Colima has not written yet proves nothing, and a restart no
    // observation asked for would stop every stack on the profile.
    assert_eq!(colima.drift_in_config("dev", Some("memory: 32\n")), None);
    assert_eq!(colima.drift_in_config("dev", None), None);
    assert_eq!(colima.drift_in_config("dev", Some(": not yaml :")), None);
    // A profile the caller does not declare is never reported as drifted.
    assert_eq!(
        colima.drift_in_config("unmanaged", Some("forwardAgent: false\n")),
        None
    );
}

#[test]
fn managed_drift_reads_the_profiles_own_config_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let profile_dir = temp.path().join("build");
    fs::create_dir_all(&profile_dir).expect("mkdir profile");
    fs::write(profile_dir.join("colima.yaml"), "forwardAgent: false\n").expect("write config");

    assert_eq!(
        handle(temp.path(), "containerd", 128).drift("build"),
        Some(ManagedColimaProfileDrift::SshAgentForwardingDisabled)
    );
}

/// Each notice names the profile it is about, a recreated profile says what it
/// lost, and the drift warning names the command that repairs it.
#[test]
fn managed_profile_notices_name_the_profile_and_what_a_deletion_lost() {
    for notice in [
        colima_profile_creation_notice("build"),
        colima_profile_recreated_notice("build"),
    ] {
        assert!(notice.contains("`build`"), "{notice}");
    }
    let recreated = colima_profile_recreated_notice("build");
    for lost in ["containers", "images", "volumes"] {
        assert!(recreated.contains(lost), "{recreated}");
    }
    assert!(colima_profile_start_notice("dev").contains("`dev`"));

    let drift = ManagedColimaProfileDrift::SshAgentForwardingDisabled.warning("dev");
    assert!(drift.contains("`dev`"), "{drift}");
    assert!(drift.contains("`colima restart dev`"), "{drift}");
    assert!(drift.contains("Restarting stops every stack"), "{drift}");
}

#[cfg(target_os = "macos")]
#[test]
fn managed_profile_prepare_writes_both_agent_forwarding_keys() {
    let temp = tempfile::tempdir().expect("tempdir");
    handle(temp.path(), "containerd", 128)
        .prepare("dev", None)
        .expect("prepare profile");

    let parsed =
        parse_yaml(&fs::read_to_string(temp.path().join("dev/colima.yaml")).expect("read config"));
    let root = parsed.as_mapping().expect("yaml mapping");
    for key in ["sshAgent", "forwardAgent"] {
        assert_eq!(
            root.get(yaml_key(key)).and_then(serde_yaml::Value::as_bool),
            Some(true),
            "{key} must be true so the managed config matches the managed start"
        );
    }
}

#[test]
fn profile_config_home_resolution_prefers_explicit_then_home() {
    let root = tempfile::tempdir().expect("fixture");
    let isolated = root.path().join("isolated");
    assert_eq!(
        colima_home_from(
            Some(isolated.as_os_str().to_owned()),
            Some(root.path().join("home").as_os_str().to_owned()),
        ),
        Some(isolated.clone())
    );
    // An empty COLIMA_HOME counts as unset.
    assert_eq!(
        colima_home_from(Some("".into()), Some(root.path().as_os_str().to_owned()),),
        Some(root.path().join(".colima"))
    );
    assert_eq!(colima_home_from(None, None), None);

    fs::create_dir_all(isolated.join("build")).expect("profile directory");
    fs::write(
        isolated.join("build/colima.yaml"),
        "forwardAgent: false\nmounts: []\n",
    )
    .expect("profile config");
    let colima = Colima::new(&isolated, "containerd")
        .with_managed(build_profile())
        .expect("build profile");
    assert_eq!(
        colima.config_path("build").expect("path"),
        isolated.join("build/colima.yaml")
    );
    assert_eq!(colima.profile_mounts("build"), Some(Vec::new()));
    assert_eq!(
        colima.drift("build"),
        Some(ManagedColimaProfileDrift::SshAgentForwardingDisabled)
    );
}

#[test]
fn colima_start_configuration_uses_home_or_root_and_clears_temp_overrides() {
    let fixture = tempfile::tempdir().expect("fixture");
    assert_eq!(
        start_directory(Some(fixture.path().to_owned())),
        fixture.path()
    );
    #[cfg(unix)]
    assert_eq!(
        start_directory(Some(fixture.path().join("missing"))),
        Path::new("/")
    );
    assert_eq!(start_directory(None), start_directory(Some(PathBuf::new())));

    let mut command = Command::new("colima");
    command.current_dir(fixture.path().join("checkout"));
    command
        .env("TMPDIR", "scratch")
        .env("TMP", "scratch")
        .env("TEMP", "scratch");
    configure_colima_start(&mut command);
    assert!(command.get_current_dir().is_some());
    let env: Vec<_> = command.get_envs().collect();
    for key in ["TMPDIR", "TMP", "TEMP"] {
        assert!(
            env.iter()
                .any(|(name, value)| *name == key && value.is_none()),
            "{key}"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn prepare_managed_colima_profile_sets_mount_inotify_false_and_skips_unmanaged() {
    let fixture = tempfile::tempdir().expect("tempdir");
    let colima_home = fixture.path().join(".colima");
    let colima = handle(&colima_home, "containerd", 64);

    // Fresh managed profiles write `mountInotify: false`.
    for profile in ["dev", "build"] {
        colima
            .prepare(profile, None)
            .expect("prepare fresh managed profile");
        let parsed = parse_yaml(
            &fs::read_to_string(colima_home.join(profile).join("colima.yaml"))
                .expect("read config"),
        );
        assert_eq!(
            parsed
                .get("mountInotify")
                .and_then(serde_yaml::Value::as_bool),
            Some(false),
            "{profile}: fresh managed config sets mountInotify: false"
        );
    }

    // Existing managed config with `mountInotify: true` is rewritten to `false`.
    let existing_path = colima_home.join("dev/colima.yaml");
    fs::write(&existing_path, "memory: 16\nmountInotify: true\n").expect("write existing config");
    colima
        .prepare("dev", None)
        .expect("prepare existing managed profile");
    let parsed = parse_yaml(&fs::read_to_string(&existing_path).expect("read rewritten config"));
    assert_eq!(
        parsed
            .get("mountInotify")
            .and_then(serde_yaml::Value::as_bool),
        Some(false),
        "existing managed config rewrites mountInotify to false"
    );

    // Unmanaged profiles are never created or modified.
    colima
        .prepare("unmanaged-missing", None)
        .expect("skip unmanaged missing profile");
    assert!(
        !colima_home.join("unmanaged-missing/colima.yaml").exists(),
        "unmanaged profile config must not be created"
    );

    let unmanaged_dir = colima_home.join("unmanaged-existing");
    fs::create_dir_all(&unmanaged_dir).expect("mkdir unmanaged");
    let unmanaged_config = unmanaged_dir.join("colima.yaml");
    let original = "memory: 4\nmountInotify: true\n";
    fs::write(&unmanaged_config, original).expect("write unmanaged config");
    colima
        .prepare("unmanaged-existing", None)
        .expect("skip unmanaged existing profile");
    assert_eq!(
        fs::read_to_string(&unmanaged_config).expect("read unmanaged config"),
        original,
        "unmanaged profile config must remain untouched"
    );
}

#[test]
fn colima_start_command_disables_mount_inotify_only_for_managed_profiles() {
    let colima = handle("/unused-home", "containerd", 64);
    for profile in ["dev", "build"] {
        let command = colima.start_command(profile, None);
        assert!(
            command.args.contains(&"--mount-inotify=false".to_owned()),
            "{profile}: missing --mount-inotify=false in {:?}",
            command.args
        );
    }

    let unmanaged = colima.start_command("custom", None);
    assert!(
        !unmanaged.args.contains(&"--mount-inotify=false".to_owned()),
        "unmanaged profile must omit --mount-inotify=false: {:?}",
        unmanaged.args
    );
}

#[test]
fn profile_mounts_parse_both_forms() {
    let config = "mounts:\n  - location: /Users/dev/src\n    writable: true\n  - /Users/dev/data:w\n  - location: /Users/dev/read\n    mountPoint: /Users/dev/read\n  - /opt/tools\n";
    assert_eq!(
        colima_profile_mounts_in_config(config),
        Some(vec![
            ColimaProfileMount {
                location: PathBuf::from("/Users/dev/src"),
                writable: true,
            },
            ColimaProfileMount {
                location: PathBuf::from("/Users/dev/data"),
                writable: true,
            },
            ColimaProfileMount {
                location: PathBuf::from("/Users/dev/read"),
                writable: false,
            },
            ColimaProfileMount {
                location: PathBuf::from("/opt/tools"),
                writable: false,
            },
        ])
    );
    // A guest path other than the host path is refused, not guessed at.
    let remapped = "mounts:\n  - location: /a\n    mountPoint: /b\n";
    assert_eq!(colima_profile_mounts_in_config(remapped), None);
    let mut profile = dev_profile();
    profile.mounts = Some(vec![ColimaProfileMount {
        location: PathBuf::from("/a"),
        writable: false,
    }]);
    let colima = Colima::new("/unused-home", "containerd")
        .with_managed(profile)
        .expect("profile with declared mounts");
    for unreadable in [remapped, "mounts: /a\n"] {
        assert_eq!(
            colima.drift_in_config("dev", Some(unreadable)),
            Some(ManagedColimaProfileDrift::MountsUnreadable),
        );
    }
    // No `mounts` key is an empty list, and an unreadable config is unknown.
    assert_eq!(
        colima_profile_mounts_in_config("memory: 2\n"),
        Some(Vec::new())
    );
    assert_eq!(colima_profile_mounts_in_config("[unclosed"), None);
}

#[test]
fn managed_profiles_are_validated() {
    let refused = |profile: ManagedProfile| {
        Colima::new("/unused-home", "containerd")
            .with_managed(profile)
            .is_err()
    };
    let named = |name: &str| ManagedProfile {
        name: name.to_owned(),
        ..dev_profile()
    };
    assert!(refused(named("../escape")));
    assert!(refused(named("-flag")));
    assert!(refused(named("")));
    assert!(refused(ManagedProfile {
        memory_gib: GibRange::new(32, 4),
        ..dev_profile()
    }));
    assert!(refused(ManagedProfile {
        swap_marker: "  ".to_owned(),
        ..dev_profile()
    }));

    let colima = handle("/unused-home", "containerd", 128);
    assert!(
        colima.clone().with_managed(dev_profile()).is_err(),
        "declared twice"
    );
    assert!(colima.config_path("a/b").is_err());
}

#[test]
fn non_macos_prepare_and_start_invocation_refuse_without_writing_config() {
    let temp = tempfile::tempdir().expect("tempdir");
    let colima = handle(temp.path(), "containerd", 128);

    let err = colima
        .prepare_for_os("linux", "dev", None)
        .expect_err("prepare must refuse outside macOS");
    assert!(err.to_string().contains("only supported on macOS"), "{err}");
    assert!(
        !temp.path().join("dev").exists(),
        "refused prepare must not create profile directory or colima.yaml"
    );

    let err = colima
        .start_invocation_for_os("linux", "dev", None, Duration::from_secs(1))
        .expect_err("start_invocation must refuse outside macOS");
    assert!(
        matches!(
            err,
            super::ColimaError::UnsupportedPlatform {
                operation: "colima start"
            }
        ),
        "expected UnsupportedPlatform, got {err:?}"
    );
}
