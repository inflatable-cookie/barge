//! The CLI's contract: the JSON envelope's `schema` field, the exit codes and
//! the verbs the brief lists. Every fixture is a temporary directory; the
//! registered mount is a folder inside it, so nothing touches a real drive.

// An integration test target is its own crate, and its fixture helpers are not
// inside a `#[test]` function, where `clippy.toml` grants the exception. Tests
// may unwrap, expect and panic; the shipped crates may not.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use support::{
    parse_document, register_machine, run_with_stdin, stderr, stdout, stub_daemon,
    stub_daemon_routes, stub_paired_daemon_routes, Fixture, TEST_UUID,
};

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

#[test]
fn invalid_volume_warns_and_other_volumes_remain_visible() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());
    let path = fixture.state.join("volumes.json");
    let document = std::fs::read_to_string(&path).unwrap();
    let invalid = r#"{ "name" : "Future", "unknown" : [ 1, 2 ] }"#;
    let document = document.replacen(r#""volumes": ["#, &format!(r#""volumes": [{invalid},"#), 1);
    std::fs::write(&path, document).unwrap();
    let output = fixture.json(&["volume", "list"]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(stderr(&output).contains("skipping invalid volume"));
    let result = parse_document(&output);
    assert_eq!(result["data"]["volumes"].as_array().unwrap().len(), 1);
    assert!(fixture
        .run(&["volume", "remove", "Builds"])
        .status
        .success());
    assert!(std::fs::read_to_string(path).unwrap().contains(invalid));
}

fn register(fixture: &Fixture) -> Output {
    fixture.run(&[
        "volume",
        "register",
        "--name",
        "Builds",
        "--mount",
        fixture.mount(),
        "--reserve",
        "20GiB",
    ])
}

/// A `volumes.json` a newer Barge wrote must not break this build: the reader
/// ignores what it does not know, `list` and `status` still report every volume,
/// and a write puts the unknown fields back.
/// A removed volume leaves no record behind: an area still naming it used to
/// make `volume list` and `status` refuse the whole account.
#[test]
fn volume_list_and_status_still_work_after_a_volume_is_removed() {
    let fixture = Fixture::new();
    let added = register(&fixture);
    assert!(added.status.success(), "{}", stderr(&added));
    let declared = fixture.json(&[
        "area",
        "add",
        "--namespace",
        "test",
        "--name",
        "pool",
        "--volume",
        "Builds",
    ]);
    assert!(declared.status.success(), "{}", stderr(&declared));

    let removed = fixture.json(&["volume", "remove", "Builds"]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    let removed = parse_document(&removed);
    assert_eq!(removed["data"]["volume_name"], "Builds");
    assert_eq!(removed["data"]["ejected"], false);
    assert_eq!(
        removed["data"]["forgotten_areas"],
        serde_json::json!(["test/pool"])
    );

    for command in [
        &["volume", "list"][..],
        &["status"][..],
        &["area", "list"][..],
    ] {
        let document = fixture.json(command);
        assert!(
            document.status.success(),
            "{command:?}: {}",
            stderr(&document)
        );
        let document = parse_document(&document);
        if let Some(volumes) = document["data"]["volumes"].as_array() {
            assert!(volumes.is_empty(), "{command:?}: {volumes:?}");
        }
        if let Some(areas) = document["data"]["areas"].as_array() {
            assert!(areas.is_empty(), "{command:?}: {areas:?}");
        }
    }

    // The human summary reads after the removal too.
    let human = fixture.run(&["status"]);
    assert!(human.status.success(), "{}", stderr(&human));
    assert!(
        stdout(&human).contains("no volumes registered"),
        "{}",
        stdout(&human)
    );
}

#[test]
fn a_volumes_file_from_a_newer_barge_still_lists_and_reports() {
    let fixture = Fixture::new();
    let ram_mount = fixture.temp.folder("ram-mount").unwrap();
    let document = serde_json::json!({
        "schema": "barge.volumes/1",
        "future_document": {"written_by": "barge/9"},
        "volumes": [
            {
                "name": "Builds",
                "uuid": TEST_UUID,
                "mount": fixture.mount(),
                "root_dir": "",
                "availability": "permanent",
                "durability": "expendable",
                "reserve_bytes": 21474836480_u64,
                "floor_bytes": 0,
                "future_volume": {"tier": "fast", "shards": [{"name": "one"}]},
            },
            {
                "name": "RAM",
                "uuid": "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE",
                "mount": ram_mount,
                "root_dir": "barge-ram-aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
                "availability": "ephemeral",
                "durability": "expendable",
                "reserve_bytes": 268435456_u64,
                "floor_bytes": 0,
                "ram": {
                    "size_bytes": 1073741824_u64,
                    "source": "tmpfs",
                    "future_ram": {"prefetch": true},
                },
                "future_volume": {"tier": "memory"},
            }
        ],
    });
    std::fs::write(
        fixture.state.join("volumes.json"),
        serde_json::to_vec_pretty(&document).unwrap(),
    )
    .unwrap();

    let list = fixture.json(&["volume", "list"]);
    assert!(list.status.success(), "{}", stderr(&list));
    let list = parse_document(&list);
    let names = list["data"]["volumes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|volume| volume["name"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Builds", "RAM"]);
    // The documented document carries only the fields this build understands.
    assert_eq!(list["data"]["volumes"][1]["ram"]["source"], "tmpfs");
    assert!(list["data"]["volumes"][1]["ram"]["future_ram"].is_null());
    assert!(list["data"]["volumes"][0]["future_volume"].is_null());

    let status = fixture.json(&["status"]);
    assert!(status.status.success(), "{}", stderr(&status));
    assert_eq!(
        parse_document(&status)["data"]["volumes"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let ram = fixture.json(&["volume", "status", "RAM"]);
    assert!(ram.status.success(), "{}", stderr(&ram));
    assert_eq!(parse_document(&ram)["data"]["state"]["state"], "absent");

    // A write by this build keeps what a newer one stored. (The test seam gives
    // every mount one identity, so the written volume is a tmpfs RAM one.)
    let spare = fixture.temp.folder("spare-mount").unwrap();
    let registered = fixture.json(&[
        "volume",
        "add-ram",
        "--name",
        "Spare",
        "--size",
        "64MiB",
        "--reserve",
        "16MiB",
        "--mount",
        spare.to_str().unwrap(),
    ]);
    assert!(registered.status.success(), "{}", stderr(&registered));
    let stored: Value =
        serde_json::from_slice(&std::fs::read(fixture.state.join("volumes.json")).unwrap())
            .unwrap();
    assert_eq!(
        stored["future_document"],
        serde_json::json!({"written_by": "barge/9"})
    );
    assert_eq!(
        stored["volumes"][0]["future_volume"],
        serde_json::json!({"tier": "fast", "shards": [{"name": "one"}]})
    );
    assert_eq!(
        stored["volumes"][1]["ram"]["future_ram"],
        serde_json::json!({"prefetch": true})
    );
}

#[test]
fn a_folder_made_by_hand_is_listed_and_reported_but_is_never_a_root() {
    let fixture = Fixture::new();
    let output = register(&fixture);
    assert!(output.status.success(), "{}", stderr(&output));

    let created = fixture.json(&[
        "scratch",
        "new",
        "--volume",
        "Builds",
        "--project",
        "tests",
        "--label",
        "run",
        "--ttl",
        "60",
    ]);
    assert!(created.status.success(), "{}", stderr(&created));
    let document = parse_document(&created);
    let root = PathBuf::from(document["data"]["root"]["path"].as_str().unwrap());
    let by_hand = root.parent().unwrap().join("19f99a966020-c465287ff6063b11");
    std::fs::create_dir(&by_hand).unwrap();

    let roots = fixture.json(&["root", "list", "scratch/tests"]);
    assert!(roots.status.success(), "{}", stderr(&roots));
    let document = parse_document(&roots);
    assert_eq!(document["data"]["roots"].as_array().unwrap().len(), 1);
    let stragglers = document["data"]["stragglers"].as_array().unwrap();
    assert_eq!(stragglers.len(), 1);
    assert!(stragglers[0]["reason"]
        .as_str()
        .unwrap()
        .contains("not a recognized Barge root"));

    let doctor = fixture.json(&["doctor"]);
    let document = parse_document(&doctor);
    assert_eq!(document["data"]["straggler_areas"][0]["count"], 1);
    assert_eq!(
        document["data"]["straggler_areas"][0]["examples"][0]["path"],
        by_hand.display().to_string().as_str()
    );

    // The human report names each entry with its reason, and says what
    // maintenance does with it in each mode.
    let human = fixture.run(&["doctor"]);
    let text = stdout(&human);
    assert!(
        text.contains(&format!(
            "{}: no .barge-root.json: not a recognized Barge root",
            by_hand.display()
        )),
        "{text}"
    );
    assert!(
        text.contains("area scratch/tests keeps 1 entry not recognized as Barge roots"),
        "{text}"
    );
    assert!(text.contains("in report mode"), "{text}");
    assert!(
        text.contains("in delete mode it removes one only after nothing in it has changed for the grace period"),
        "{text}"
    );
}

#[test]
fn the_cli_registers_reports_and_manages_roots() {
    let fixture = Fixture::new();
    let output = register(&fixture);
    assert!(output.status.success(), "{}", stderr(&output));

    let status = fixture.json(&["volume", "status", "Builds"]);
    assert!(status.status.success(), "{}", stderr(&status));
    let document = parse_document(&status);
    assert_eq!(document["schema"], "barge.volume/1");
    assert_eq!(document["data"]["state"]["state"], "present");
    assert_eq!(
        document["data"]["volume"]["uuid"], TEST_UUID,
        "the volume identity is read at the mount"
    );

    let fallback = fixture.temp.child("internal-pool");
    let absent = format!("fallback:{}", fallback.display());
    let declared = fixture.json(&[
        "area",
        "declare",
        "--namespace",
        "oxide",
        "--name",
        "pool",
        "--volume",
        "Builds",
        "--absent",
        &absent,
        "--soft-cap",
        "1MiB",
    ]);
    assert!(declared.status.success(), "{}", stderr(&declared));
    let document = parse_document(&declared);
    assert_eq!(document["schema"], "barge.area-declared/1");
    assert_eq!(document["data"]["area"]["absent"]["kind"], "fallback");

    let areas = fixture.json(&["area", "list", "--volume", "Builds"]);
    assert!(areas.status.success(), "{}", stderr(&areas));
    let document = parse_document(&areas);
    assert_eq!(document["schema"], "barge.areas/1");
    assert_eq!(document["data"]["areas"][0]["name"], "pool");

    let created = fixture.json(&[
        "scratch",
        "new",
        "--volume",
        "Builds",
        "--project",
        "tests",
        "--label",
        "run",
        "--ttl",
        "60",
    ]);
    assert!(created.status.success(), "{}", stderr(&created));
    let document = parse_document(&created);
    assert_eq!(document["schema"], "barge.scratch/1");
    let id = document["data"]["root"]["id"]
        .as_str()
        .expect("a root id")
        .to_string();
    let path = PathBuf::from(document["data"]["root"]["path"].as_str().unwrap());
    assert!(path.is_dir());

    let roots = fixture.json(&["root", "list", "scratch/tests"]);
    assert!(roots.status.success(), "{}", stderr(&roots));
    let document = parse_document(&roots);
    assert_eq!(document["schema"], "barge.roots/1");
    assert_eq!(document["data"]["bytes_included"], false);
    assert_eq!(document["data"]["roots"][0]["id"], id.as_str());

    let roots_with_bytes = fixture.json(&["root", "list", "scratch/tests", "--bytes"]);
    assert!(
        roots_with_bytes.status.success(),
        "{}",
        stderr(&roots_with_bytes)
    );
    let document = parse_document(&roots_with_bytes);
    assert_eq!(document["data"]["bytes_included"], true);
    assert!(document["data"]["roots"][0]["bytes"].as_u64().unwrap() > 0);

    let pinned = fixture.json(&[
        "root",
        "pin",
        "scratch/tests",
        &id,
        "--reason",
        "kept for a rerun",
    ]);
    assert!(pinned.status.success(), "{}", stderr(&pinned));
    let refused = fixture.run(&["root", "evict", "scratch/tests", &id]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(stderr(&refused).contains("pinned"), "{}", stderr(&refused));

    assert_eq!(parse_document(&pinned)["schema"], "barge.root-action/1");
    let unpinned = fixture.json(&["root", "unpin", "scratch/tests", &id]);
    assert!(unpinned.status.success(), "{}", stderr(&unpinned));
    assert_eq!(parse_document(&unpinned)["schema"], "barge.root-action/1");
    let evicted = fixture.json(&["root", "evict", "scratch/tests", &id]);
    assert!(evicted.status.success(), "{}", stderr(&evicted));
    let document = parse_document(&evicted);
    assert_eq!(document["schema"], "barge.root-evicted/1");
    assert_eq!(document["data"]["action"], "evicted");
    assert!(!path.exists());

    let pruned = fixture.json(&["prune", "--volume", "Builds", "--dry-run"]);
    assert!(pruned.status.success(), "{}", stderr(&pruned));
    let document = parse_document(&pruned);
    assert_eq!(document["schema"], "barge.prune/1");
    assert_eq!(document["data"]["prune"]["dry_run"], true);

    let swept = fixture.json(&["scratch", "sweep", "--volume", "Builds"]);
    assert!(swept.status.success(), "{}", stderr(&swept));
    assert_eq!(parse_document(&swept)["schema"], "barge.sweep/1");

    let status = fixture.json(&["status"]);
    assert!(status.status.success(), "{}", stderr(&status));
    let document = parse_document(&status);
    assert_eq!(document["schema"], "barge.status/1");
    assert_eq!(document["data"]["volumes"][0]["name"], "Builds");
    assert_eq!(document["data"]["volumes"][0]["state"]["state"], "present");
}

#[test]
fn the_cli_maps_refusals_and_usage_to_their_exit_codes() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());

    let duplicate = fixture.run(&[
        "volume",
        "register",
        "--name",
        "Other",
        "--mount",
        fixture.mount(),
        "--uuid",
        "00000000-0000-0000-0000-000000000000",
    ]);
    assert_eq!(duplicate.status.code(), Some(1), "{}", stderr(&duplicate));
    assert_eq!(stderr(&duplicate), format!("barge: volume at {} is {TEST_UUID}, not the declared 00000000-0000-0000-0000-000000000000\n", fixture.mount()));

    let missing = fixture.json(&["volume", "status", "Missing"]);
    assert_eq!(missing.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&missing.stderr).expect("a JSON error document");
    assert_eq!(error["schema"], "barge.error/1");
    assert_eq!(error["error"]["kind"], "not_found");

    let usage = fixture.run(&["volume", "register"]);
    assert_eq!(usage.status.code(), Some(2), "{}", stderr(&usage));
    let usage = fixture.run(&["nonsense"]);
    assert_eq!(usage.status.code(), Some(2), "{}", stderr(&usage));

    let declared = fixture.run(&[
        "area",
        "declare",
        "--namespace",
        "oxide",
        "--name",
        "pool",
        "--volume",
        "Builds",
        "--soft-cap",
        "1MiB",
    ]);
    assert!(declared.status.success(), "{}", stderr(&declared));
    let mismatch = fixture.run(&[
        "area",
        "declare",
        "--namespace",
        "oxide",
        "--name",
        "pool",
        "--volume",
        "Builds",
        "--soft-cap",
        "2MiB",
    ]);
    assert_eq!(mismatch.status.code(), Some(1), "{}", stderr(&mismatch));
    assert!(
        stderr(&mismatch).contains("soft_cap_bytes"),
        "{}",
        stderr(&mismatch)
    );
}

#[test]
fn an_area_reports_where_its_roots_go() {
    let fixture = Fixture::new();
    let fallback = fixture.temp.folder("internal-pool").unwrap();
    let absent = format!("fallback:{}", fallback.display());
    assert!(register(&fixture).status.success());
    let declared = fixture.run(&[
        "area",
        "declare",
        "--namespace",
        "oxide",
        "--name",
        "outputs",
        "--volume",
        "Builds",
        "--absent",
        &absent,
    ]);
    assert!(declared.status.success(), "{}", stderr(&declared));

    let areas = fixture.json(&["area", "list", "--volume", "Builds"]);
    let document = parse_document(&areas);
    let area = &document["data"]["areas"][0];
    assert_eq!(area["fallback"], false);
    let location = area["location"].as_str().expect("a volume location");
    assert!(Path::new(location).is_absolute());
    assert!(Path::new(location).starts_with(&fixture.mount));
    assert_eq!(area["absent"]["path"], fallback.to_str().unwrap());
}

#[test]
fn env_rejects_json_output() {
    let fixture = Fixture::new();
    let output = fixture.json(&["env"]);
    assert_eq!(output.status.code(), Some(2));
    assert!(stdout(&output).is_empty());
    assert!(stderr(&output).contains("does not support --json"));
}

#[test]
fn machine_power_confirms_restart_and_shutdown_unless_yes_is_given() {
    let fixture = Fixture::new();
    let (port, requests) = stub_daemon(
        202,
        r#"{"schema":"barge.power-result/1","action":"shutdown","deadline_unix_ms":15000}"#,
    );
    register_machine(&fixture, port);

    let declined = run_with_stdin(&fixture, &["machine", "restart", "pc"], "n\n");
    assert_eq!(declined.status.code(), Some(1), "{}", stderr(&declined));
    assert!(
        stderr(&declined).contains("restart pc in 15s? [y/N]"),
        "{}",
        stderr(&declined)
    );
    assert!(
        stderr(&declined).contains("was not confirmed"),
        "{}",
        stderr(&declined)
    );
    assert!(
        requests.lock().unwrap().is_empty(),
        "a declined confirmation sends nothing"
    );

    let confirmed = run_with_stdin(&fixture, &["machine", "shutdown", "pc"], "yes\n");
    assert_eq!(confirmed.status.code(), Some(0), "{}", stderr(&confirmed));
    // The human line shows the deadline in local time, which depends on the
    // machine's zone, so the test checks its shape and not a fixed clock.
    let line = stdout(&confirmed);
    assert!(
        line.starts_with("scheduled shutdown of pc for ")
            && line.contains(" local (in 15s), cancellable with `barge machine cancel pc`"),
        "{line}"
    );
    assert!(!line.contains("15000"), "{line}");
    assert_eq!(requests.lock().unwrap().len(), 1);
    let sent = requests.lock().unwrap()[0].clone();
    assert!(sent.starts_with("POST /v1/power "), "{sent}");
    assert!(sent.contains(r#""action":"shutdown""#), "{sent}");

    let assume_yes = fixture.run(&["machine", "restart", "pc", "--yes", "--delay", "5s"]);
    assert_eq!(assume_yes.status.code(), Some(0), "{}", stderr(&assume_yes));
    assert!(
        stderr(&assume_yes).is_empty(),
        "--yes asks nothing: {}",
        stderr(&assume_yes)
    );
    let sent = requests.lock().unwrap()[1].clone();
    assert!(sent.contains(r#""delay_s":5"#), "{sent}");
}

#[test]
fn machine_sleep_sends_at_once_and_status_reports_what_the_daemon_said() {
    let fixture = Fixture::new();
    let (port, requests) = stub_daemon_routes(vec![
        (
            "/v1/power/cancel",
            200,
            r#"{"schema":"barge.power-cancel-result/1","cancelled":true}"#,
        ),
        (
            "/v1/power",
            202,
            r#"{"schema":"barge.power-result/1","action":"sleep","deadline_unix_ms":15042}"#,
        ),
        (
            "/v1/state",
            200,
            r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"pending":{"action":"sleep","deadline_unix_ms":15042},"machine_id":"mid-1","keep_awake_until_unix_ms":600042,"load":{"mem_available_bytes":2147483648,"mem_total_bytes":4294967296,"mem_pressure":0.02,"load_per_core":0.5,"user_active":true}}"#,
        ),
    ]);
    register_machine(&fixture, port);

    let sleep = fixture.json(&["machine", "sleep", "pc"]);
    assert_eq!(parse_document(&sleep)["schema"], "barge.machine-power/1");
    assert_eq!(sleep.status.code(), Some(0), "{}", stderr(&sleep));
    assert!(
        requests.lock().unwrap()[0].contains(r#""action":"sleep","delay_s":15"#),
        "{:?}",
        requests.lock().unwrap()
    );

    let status = fixture.json(&["machine", "status", "pc"]);
    assert_eq!(status.status.code(), Some(0), "{}", stderr(&status));
    let document = parse_document(&status);
    assert_eq!(document["schema"], "barge.machine-status/1");
    assert_eq!(document["data"]["machine_state"]["power"], "awake");
    assert_eq!(
        document["data"]["machine_state"]["pending"]["action"],
        "sleep"
    );
    assert_eq!(
        document["data"]["machine_state"]["load"]["mem_available_bytes"],
        2_147_483_648u64
    );
    assert_eq!(
        document["data"]["machine_state"]["keep_awake_until_unix_ms"],
        600042u64
    );
    assert!(requests.lock().unwrap()[1].starts_with("GET /v1/state?load=1&runs=1&power=1 "));

    let cancel = fixture.json(&["machine", "cancel", "pc"]);
    assert_eq!(cancel.status.code(), Some(0), "{}", stderr(&cancel));
    let document = parse_document(&cancel);
    assert_eq!(document["schema"], "barge.machine-cancel/1");
    assert_eq!(document["data"]["cancelled"], true);
    assert!(
        requests
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .starts_with("POST /v1/power/cancel "),
        "{:?}",
        requests.lock().unwrap()
    );
}

#[test]
fn machine_status_prints_requested_load() {
    let fixture = Fixture::new();
    let (port, requests) = stub_daemon_routes(vec![(
        "/v1/state",
        200,
        r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"machine_id":"mid-1","keep_awake_until_unix_ms":600042,"run_mounts":[{"path":"/opt/tools","writable":false}],"load":{"mem_available_bytes":2147483648,"mem_total_bytes":4294967296,"load_per_core":0.5,"user_active":false}}"#,
    )]);
    register_machine(&fixture, port);

    let status = fixture.run(&["machine", "status", "pc"]);
    assert_eq!(status.status.code(), Some(0), "{}", stderr(&status));
    assert!(stdout(&status)
        .contains("load: 2.0 GiB available, 4.0 GiB total, load/core 0.50, user idle"));
    assert!(stdout(&status).contains("run mount: /opt/tools (read-only)"));
    assert!(requests.lock().unwrap()[0].starts_with("GET /v1/state?load=1&runs=1&power=1 "));
    assert!(stdout(&status).contains("awake until"));
}

#[test]
fn a_machine_without_a_mac_can_use_a_wake_command_and_status_reports_it() {
    let fixture = Fixture::new();
    let (port, _) = stub_daemon(
        200,
        r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"machine_id":"vm-id"}"#,
    );
    let port = port.to_string();
    let added = fixture.json(&[
        "machine",
        "add",
        "--name",
        "vm",
        "--hostname",
        "localhost",
        "--daemon-port",
        &port,
        "--wake-command",
        "[\"/usr/bin/true\"]",
        "--wake-timeout",
        "150",
    ]);
    assert!(added.status.success(), "{}", stderr(&added));
    let machine = parse_document(&added);
    assert_eq!(machine["data"]["machine"]["mac"], Value::Null);
    assert_eq!(
        machine["data"]["machine"]["wake_command"],
        serde_json::json!(["/usr/bin/true"])
    );
    assert_eq!(machine["data"]["machine"]["wake_timeout_s"], 150);

    let wake = fixture.json(&["machine", "wake", "vm"]);
    assert!(wake.status.success(), "{}", stderr(&wake));
    assert_eq!(parse_document(&wake)["data"]["method"], "command");

    let status = fixture.json(&["machine", "status", "vm"]);
    assert!(status.status.success(), "{}", stderr(&status));
    assert_eq!(
        parse_document(&status)["data"]["wake_command"],
        serde_json::json!(["/usr/bin/true"])
    );
    assert_eq!(parse_document(&status)["data"]["wake_timeout_s"], 150);
}

#[test]
fn machine_add_rejects_bad_wake_argv_and_missing_mac() {
    let fixture = Fixture::new();
    for (arguments, expected) in [
        (
            vec!["machine", "add", "--name", "vm", "--hostname", "localhost"],
            "--mac is required",
        ),
        (
            vec![
                "machine",
                "add",
                "--name",
                "vm",
                "--hostname",
                "localhost",
                "--wake-command",
                "not-json",
            ],
            "JSON string array",
        ),
        (
            vec![
                "machine",
                "add",
                "--name",
                "vm",
                "--hostname",
                "localhost",
                "--wake-command",
                "[]",
            ],
            "non-empty program",
        ),
        (
            vec![
                "machine",
                "add",
                "--name",
                "vm",
                "--hostname",
                "localhost",
                "--mac",
                "00:11:22:33:44:55",
                "--wake-timeout",
                "9",
            ],
            "10 and 600 seconds",
        ),
        (
            vec![
                "machine",
                "add",
                "--name",
                "vm",
                "--hostname",
                "localhost",
                "--mac",
                "00:11:22:33:44:55",
                "--wake-timeout",
                "601",
            ],
            "10 and 600 seconds",
        ),
    ] {
        let result = fixture.run(&arguments);
        assert_eq!(result.status.code(), Some(2), "{}", stderr(&result));
        assert!(stderr(&result).contains(expected), "{}", stderr(&result));
    }
}

#[test]
fn an_unreachable_daemon_is_reported_as_unreachable() {
    let fixture = Fixture::new();
    let closed = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    register_machine(&fixture, port);

    let status = fixture.run(&["machine", "status", "pc"]);
    assert_eq!(status.status.code(), Some(3), "{}", stderr(&status));
    assert!(
        stderr(&status).contains("is unreachable"),
        "{}",
        stderr(&status)
    );
    assert!(!stderr(&status).contains("asleep"), "{}", stderr(&status));

    let shutdown = fixture.run(&["machine", "shutdown", "pc", "--yes"]);
    assert_eq!(shutdown.status.code(), Some(3), "{}", stderr(&shutdown));
    assert!(
        stderr(&shutdown).contains("unreachable"),
        "{}",
        stderr(&shutdown)
    );

    let json = fixture.json(&["machine", "status", "pc"]);
    assert_eq!(json.status.code(), Some(3));
    let error: Value = serde_json::from_slice(&json.stderr).expect("a JSON error document");
    assert_eq!(error["schema"], "barge.error/1");
    assert_eq!(error["error"]["kind"], "io");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("unreachable"));
}

#[test]
fn machine_power_refuses_an_out_of_range_delay() {
    let fixture = Fixture::new();
    let (port, requests) = stub_daemon(
        202,
        r#"{"schema":"barge.power-result/1","action":"sleep","deadline_unix_ms":0}"#,
    );
    register_machine(&fixture, port);
    let delayed = fixture.run(&["machine", "sleep", "pc", "--delay", "99999"]);
    assert_eq!(delayed.status.code(), Some(2), "{}", stderr(&delayed));
    assert!(
        stderr(&delayed).contains("delay must be"),
        "{}",
        stderr(&delayed)
    );
    assert!(requests.lock().unwrap().is_empty());
}

#[test]
fn a_machine_the_registry_cannot_validate_is_an_internal_error() {
    let fixture = Fixture::new();
    // A bad name that the builder would have refused (operator input) is an
    // unknown state when it is found on disk, so the CLI exits 3, not 2.
    std::fs::write(
        fixture.state.join("machines.json"),
        r#"{"schema":"barge.machines/1","machines":[{"name":"not a name","hostname":"pc.local","tailscale_name":null,"mac":"00:11:22:33:44:ff","broadcast":"255.255.255.255","port":9,"daemon_port":9777}]}"#,
    )
    .unwrap();
    let list = fixture.run(&["machine", "list"]);
    assert_eq!(list.status.code(), Some(3), "{}", stderr(&list));
    assert!(
        stderr(&list).contains("machine name must be"),
        "{}",
        stderr(&list)
    );

    // A port is operator input, refused where the machine is built.
    let add = fixture.run(&[
        "machine",
        "add",
        "--name",
        "pc",
        "--hostname",
        "pc.local",
        "--mac",
        "00:11:22:33:44:ff",
        "--port",
        "0",
    ]);
    assert_eq!(add.status.code(), Some(2), "{}", stderr(&add));
    assert!(stderr(&add).contains("1-65535"), "{}", stderr(&add));
}

#[test]
fn bindings_record_drift_and_doctor_report_it() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());
    let set = fixture.json(&[
        "layout", "set", "caches", "--volume", "Builds", "--path", "caches",
    ]);
    assert_eq!(parse_document(&set)["schema"], "barge.layout-updated/1");
    assert!(set.status.success(), "{}", stderr(&set));
    let destination = fixture.mount.join("caches/cargo/registry");
    std::fs::create_dir_all(&destination).unwrap();
    let home = fixture.home.clone();
    let link = home.join("registry");
    let link_text = link.to_str().unwrap();
    let destination_text = destination.to_str().unwrap();
    let plan_path = home.join("plan.json");

    let plan = fixture.json(&[
        "bind",
        "plan",
        "--consumer",
        "cargo-registry",
        "--class",
        "caches",
        "--link",
        link_text,
        "--to",
        destination_text,
    ]);
    assert!(plan.status.success(), "{}", stderr(&plan));
    let document = parse_document(&plan);
    assert_eq!(document["schema"], "barge.bind-plan/2");
    assert_eq!(document["data"]["plan"]["before"]["state"], "absent");
    assert_eq!(document["data"]["plan"]["after"]["state"], "link");
    assert_eq!(document["data"]["plan"]["replace"], false);
    assert!(!link.exists(), "plan writes nothing");
    // The reviewed plan document is what apply consumes, so carry it.
    std::fs::write(&plan_path, &plan.stdout).unwrap();

    // A target that changed after the plan was printed is refused, even though
    // the token names only its type.
    std::fs::create_dir(&link).unwrap();
    let stale = fixture.run(&[
        "bind",
        "apply",
        "--plan",
        plan_path.to_str().unwrap(),
        "--replace",
    ]);
    assert_eq!(stale.status.code(), Some(1), "{}", stderr(&stale));
    assert!(
        stderr(&stale).contains("changed since it was planned"),
        "{}",
        stderr(&stale)
    );
    std::fs::remove_dir(&link).unwrap();

    // A plan document from another schema is refused as a usage error.
    let foreign = home.join("foreign.json");
    std::fs::write(&foreign, br#"{"schema":"barge.other/1","data":{}}"#).unwrap();
    let foreign = fixture.run(&["bind", "apply", "--plan", foreign.to_str().unwrap()]);
    assert_eq!(foreign.status.code(), Some(2), "{}", stderr(&foreign));
    assert!(stderr(&foreign).contains("barge.bind-plan/2"));

    let applied = fixture.json(&["bind", "apply", "--plan", plan_path.to_str().unwrap()]);
    assert!(applied.status.success(), "{}", stderr(&applied));
    let document = parse_document(&applied);
    assert_eq!(document["schema"], "barge.binding/1");
    assert_eq!(document["data"]["action"], "applied");
    assert_eq!(document["data"]["binding"]["prior"]["state"], "absent");
    assert_eq!(document["data"]["binding"]["kind"], "link");
    assert_eq!(
        std::fs::read_link(&link).unwrap(),
        std::fs::canonicalize(&destination).unwrap(),
        "apply follows the reviewed plan"
    );

    // The same plan cannot be applied twice.
    let again = fixture.run(&["bind", "apply", "--plan", plan_path.to_str().unwrap()]);
    assert_eq!(again.status.code(), Some(1), "{}", stderr(&again));

    let list = fixture.json(&["bind", "list"]);
    assert!(list.status.success(), "{}", stderr(&list));
    let document = parse_document(&list);
    assert_eq!(document["schema"], "barge.binding-list/1");
    assert_eq!(
        document["data"]["bindings"][0]["consumer"],
        "cargo-registry"
    );

    let doctor = fixture.json(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(0), "{}", stderr(&doctor));
    let document = parse_document(&doctor);
    assert_eq!(document["schema"], "barge.doctor/1");
    assert_eq!(document["data"]["ok"], true);
    assert_eq!(document["data"]["binding_reports"][0]["state"], "ok");
    assert_eq!(
        document["data"]["volume_reports"][0]["layout"]["agrees"],
        true
    );

    // Point the link somewhere else: a drifted binding exits 1.
    std::fs::remove_file(&link).unwrap();
    let elsewhere = fixture.temp.folder("elsewhere").unwrap();
    std::os::unix::fs::symlink(&elsewhere, &link).unwrap();
    let doctor = fixture.json(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(1), "{}", stderr(&doctor));
    let document = parse_document(&doctor);
    assert_eq!(document["data"]["ok"], false);
    assert_eq!(document["data"]["binding_reports"][0]["state"], "drifted");
    assert_eq!(
        document["data"]["binding_reports"][0]["reason"],
        "the link points somewhere else"
    );

    // Undo refuses a link that changed since apply.
    let refused = fixture.run(&["bind", "undo", "cargo-registry"]);
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).contains("refusing to undo"),
        "{}",
        stderr(&refused)
    );

    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&destination, &link).unwrap();
    let undone = fixture.json(&["bind", "undo", "cargo-registry"]);
    assert!(undone.status.success(), "{}", stderr(&undone));
    assert_eq!(parse_document(&undone)["data"]["action"], "undone");
    assert!(std::fs::symlink_metadata(&link).is_err());

    std::os::unix::fs::symlink(&destination, &link).unwrap();
    let adopted = fixture.json(&[
        "bind",
        "adopt",
        "--consumer",
        "cargo-registry",
        "--class",
        "caches",
        "--link",
        link_text,
        "--to",
        destination_text,
    ]);
    assert!(adopted.status.success(), "{}", stderr(&adopted));
    let adopted = parse_document(&adopted);
    assert_eq!(adopted["schema"], "barge.binding/1");
    assert_eq!(adopted["data"]["action"], "adopted");

    let old_identity = adopted["data"]["binding"]["applied"]["identity"].clone();
    let away = fixture.mount.join("caches/cargo/registry-old");
    std::fs::rename(&destination, &away).unwrap();
    std::fs::create_dir_all(&destination).unwrap();

    let doctor = fixture.json(&["doctor"]);
    assert!(doctor.status.success(), "{}", stderr(&doctor));
    let doctor = parse_document(&doctor);
    assert_eq!(doctor["data"]["ok"], true);
    assert_eq!(
        doctor["data"]["binding_reports"][0]["state"],
        "identity_changed"
    );
    assert_eq!(
        doctor["data"]["binding_reports"][0]["expected_identity"],
        old_identity
    );
    let new_identity = doctor["data"]["binding_reports"][0]["observed_identity"].clone();
    let doctor = fixture.run(&["doctor"]);
    assert!(doctor.status.success(), "{}", stderr(&doctor));
    assert!(stdout(&doctor).contains("note: destination identity changed"));

    let refreshed = fixture.run(&[
        "bind",
        "adopt",
        "--consumer",
        "cargo-registry",
        "--class",
        "caches",
        "--link",
        link_text,
        "--to",
        destination_text,
    ]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let refreshed_text = stdout(&refreshed);
    assert!(
        refreshed_text.contains(&format!(
            "identity device {} inode {} -> device {} inode {}",
            old_identity["dev"], old_identity["ino"], new_identity["dev"], new_identity["ino"]
        )),
        "{refreshed_text}"
    );

    let refreshed = fixture.json(&[
        "bind",
        "adopt",
        "--consumer",
        "cargo-registry",
        "--class",
        "caches",
        "--link",
        link_text,
        "--to",
        destination_text,
    ]);
    assert!(refreshed.status.success(), "{}", stderr(&refreshed));
    let refreshed = parse_document(&refreshed);
    assert_eq!(refreshed["data"]["action"], "refreshed");
    assert_eq!(refreshed["data"]["previous_identity"], new_identity);
    assert_eq!(
        refreshed["data"]["binding"]["applied"]["identity"],
        new_identity
    );

    let doctor = fixture.json(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(0), "{}", stderr(&doctor));
}

#[test]
fn move_plan_lists_an_unrecorded_tart_home_link() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());
    let set = fixture.json(&[
        "layout", "set", "vms", "--volume", "Builds", "--path", "vms",
    ]);
    assert!(set.status.success(), "{}", stderr(&set));
    let tart_home = fixture.mount.join("vms/tart");
    std::fs::create_dir_all(&tart_home).unwrap();
    let link = fixture.home.join(".tart");
    std::os::unix::fs::symlink(&tart_home, &link).unwrap();

    let plan = fixture.run(&["move", "vms", "machines", "--plan"]);
    assert!(plan.status.success(), "{}", stderr(&plan));
    let plan: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(plan["unrecorded_links"].as_array().unwrap().len(), 1);
    assert_eq!(plan["unrecorded_links"][0]["location"], "tart-home");
    assert_eq!(plan["unrecorded_links"][0]["consumer"], "tart-home");
    assert_eq!(plan["unrecorded_links"][0]["link"], link.to_str().unwrap());
    assert_eq!(
        plan["unrecorded_links"][0]["after"],
        fixture.mount.join("machines/tart").to_str().unwrap()
    );
}

#[test]
fn remaining_json_contracts_and_read_only_commands() {
    let fixture = Fixture::new();
    let registration = fixture.json(&[
        "volume",
        "register",
        "--name",
        "Builds",
        "--mount",
        fixture.mount(),
    ]);
    assert!(registration.status.success(), "{}", stderr(&registration));
    assert_eq!(
        parse_document(&registration)["schema"],
        "barge.volume-registered/1"
    );
    let list = fixture.json(&["volume", "list"]);
    assert_eq!(parse_document(&list)["schema"], "barge.volume-list/1");
    let set = fixture.json(&[
        "layout", "set", "caches", "--volume", "Builds", "--path", "caches",
    ]);
    assert!(set.status.success(), "{}", stderr(&set));
    assert_eq!(parse_document(&set)["schema"], "barge.layout-updated/1");
    let show = fixture.json(&["layout", "show"]);
    assert_eq!(parse_document(&show)["schema"], "barge.layout-show/1");
    let path = fixture.json(&["path", "caches"]);
    assert!(path.status.success(), "{}", stderr(&path));
    assert_eq!(parse_document(&path)["schema"], "barge.path/1");
    let survey = fixture.json(&["survey", "Builds", "--no-bytes"]);
    assert!(survey.status.success(), "{}", stderr(&survey));
    assert_eq!(parse_document(&survey)["schema"], "barge.survey/1");
    let scratch = fixture.run(&[
        "layout", "set", "scratch", "--volume", "Builds", "--path", "scratch",
    ]);
    assert!(scratch.status.success(), "{}", stderr(&scratch));
    let env = fixture.run(&["env", "--shell", "bash"]);
    assert_eq!(env.status.code(), Some(0), "{}", stderr(&env));
    assert!(stdout(&env).contains("BARGE_SCRATCH="));

    let add = fixture.json(&[
        "machine",
        "add",
        "--name",
        "pc",
        "--hostname",
        "localhost",
        "--mac",
        "00:11:22:33:44:ff",
        "--broadcast",
        "127.0.0.1",
    ]);
    assert!(add.status.success(), "{}", stderr(&add));
    assert_eq!(parse_document(&add)["schema"], "barge.machine/1");
    assert_eq!(
        parse_document(&fixture.json(&["machine", "list"]))["schema"],
        "barge.machine-list/1"
    );
    let wake = fixture.json(&["machine", "wake", "pc"]);
    assert!(wake.status.success(), "{}", stderr(&wake));
    let wake = parse_document(&wake);
    assert_eq!(wake["schema"], "barge.machine-wake/2");
    assert_eq!(wake["data"]["bytes_sent"], 102);
    assert_eq!(
        parse_document(&fixture.json(&["machine", "remove", "pc"]))["schema"],
        "barge.machine-removed/1"
    );
}

#[test]
fn survey_classifies_by_default_and_sizes_only_with_bytes() {
    let fixture = Fixture::new();
    let registration = fixture.json(&[
        "volume",
        "register",
        "--name",
        "Builds",
        "--mount",
        fixture.mount(),
    ]);
    assert!(registration.status.success(), "{}", stderr(&registration));

    let bulk = fixture.mount.join("bulk");
    std::fs::create_dir(&bulk).unwrap();
    std::fs::write(bulk.join("payload"), vec![42_u8; 4096]).unwrap();
    std::fs::write(fixture.mount.join(".DS_Store"), b"system metadata").unwrap();

    let bare = fixture.json(&["survey", "Builds"]);
    assert!(bare.status.success(), "{}", stderr(&bare));
    let bare = parse_document(&bare);
    let bare_items = bare["data"]["items"].as_array().unwrap();
    assert!(!bare_items.is_empty());
    assert!(bare_items.iter().all(|item| item["bytes"].is_null()));

    let sized = fixture.json(&["survey", "Builds", "--bytes"]);
    assert!(sized.status.success(), "{}", stderr(&sized));
    let sized = parse_document(&sized);
    assert!(sized["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|item| { item["classification"] == "system" || item["bytes"].as_u64().is_some() }));
    let bulk_item = sized["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["path"].as_str().unwrap().ends_with("/bulk"))
        .unwrap();
    assert!(bulk_item["bytes"].as_u64().unwrap() > 0);
    let system_item = sized["data"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["classification"] == "system")
        .unwrap();
    assert!(system_item["bytes"].is_null());

    let no_bytes = fixture.json(&["survey", "Builds", "--no-bytes"]);
    assert!(no_bytes.status.success(), "{}", stderr(&no_bytes));
    assert_eq!(parse_document(&no_bytes), bare);
}

#[test]
fn usage_and_passive_commands_do_not_create_state() {
    let fixture = Fixture::new();
    let missing = fixture.temp.child("missing-state");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_barge"))
            .args(args)
            .env("BARGE_STATE_DIR", &missing)
            .env("BARGE_TEST_VOLUME_UUID", TEST_UUID)
            .env("HOME", &fixture.home)
            .output()
            .unwrap()
    };
    let list = run(&["machine", "list"]);
    assert!(list.status.success(), "{}", stderr(&list));
    assert!(!missing.exists(), "machine list created state");
    for args in [
        vec!["volume", "bogus"],
        vec!["root", "bogus"],
        vec!["scratch", "bogus"],
        vec!["skill", "bogus"],
        vec!["machine", "bogus"],
        vec!["machine", "add"],
        vec!["--json", "machine", "restart", "pc"],
        vec!["--json", "machine", "shutdown", "pc"],
        vec!["layout", "bogus"],
        vec!["area", "bogus"],
        vec!["bind", "bogus"],
        vec!["init", "--bogus"],
        // Arguments that are valid up to a missing required option are still
        // refused before the account is opened.
        vec!["layout", "set", "caches", "--path", "caches"],
    ] {
        let output = run(&args);
        assert_eq!(output.status.code(), Some(2), "{}", stderr(&output));
        assert!(!missing.exists(), "{args:?} created state");
    }
    for args in [
        vec!["status"],
        vec!["machine", "discover", "--timeout", "0"],
        vec!["machine", "status", "missing"],
        vec!["run", "status"],
        vec!["volume", "list"],
        vec!["volume", "status", "missing"],
        vec!["root", "list", "missing/area"],
        vec!["layout", "show"],
        vec!["path", "caches"],
        vec!["env"],
        vec!["survey", "missing"],
        vec!["doctor"],
        vec!["init"],
        vec!["init", "--check"],
        vec!["scratch", "defaults"],
        vec!["skill", "install", "--check"],
        vec!["skill", "install", "--dry-run"],
        // A dry run is a preview and must not create state either.
        vec!["prune", "--volume", "Builds", "--dry-run"],
    ] {
        let _ = run(&args);
        assert!(!missing.exists(), "{args:?} created state");
    }
    let help = run(&["help"]);
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout(&help).contains("usage: barge"));
    let unknown = run(&["status", "--wat"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert_eq!(stderr(&unknown), "barge: unknown option --wat\n");
    let extra = run(&["volume", "status", "one", "two"]);
    assert_eq!(extra.status.code(), Some(2));
    assert_eq!(
        stderr(&extra),
        "barge: volume status takes one <volume name>\n"
    );
    let value = run(&["path", "caches", "--project", "--json"]);
    assert_eq!(value.status.code(), Some(2));
    assert_eq!(
        stderr(&value),
        "{\"error\":{\"kind\":\"usage\",\"message\":\"--project needs a value\"},\"schema\":\"barge.error/1\"}\n"
    );
    let trailing = run(&["status", "--json"]);
    assert_eq!(trailing.status.code(), Some(0), "{}", stderr(&trailing));
    assert!(
        stdout(&trailing).contains("barge.status/1"),
        "a trailing --json prints the document: {}",
        stdout(&trailing)
    );
}

#[cfg(unix)]
#[test]
fn machine_pair_writes_owner_only_credentials_and_unpair_removes_them() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let temp = barge::testing::TempDir::new("cli-pair").unwrap();
    let state = temp.path();
    let (port, _requests) = stub_paired_daemon_routes(vec![
        (
            "/v1/pair/req-1",
            200,
            r#"{"schema":"barge.pair-status/1","request_id":"req-1","status":"approved","client_id":"cid-1"}"#,
        ),
        (
            "/v1/state",
            200,
            r#"{"schema":"barge.machine-state/2","power":"awake","observed_at_unix_ms":42,"machine_id":"mid-1","sealing_public_key":"1111111111111111111111111111111111111111111111111111111111111111","mac":"00:11:22:33:44:ff","broadcast":"127.0.0.1"}"#,
        ),
    ]);
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_barge"))
            .env("BARGE_STATE_DIR", state)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&[
        "machine",
        "add",
        "--name",
        "pc",
        "--hostname",
        "127.0.0.1",
        "--mac",
        "00:11:22:33:44:ff",
        "--daemon-port",
        &port.to_string(),
        "--broadcast",
        "127.0.0.1",
    ])
    .status
    .success());
    assert!(!run(&["machine", "pair", "pc", "1234"]).status.success());
    let paired = run(&["machine", "pair", "pc", "--client-name", "MacBook"]);
    assert!(paired.status.success(), "{}", stderr(&paired));
    assert!(stdout(&paired).contains("pairing code for pc:"));
    let path = state.join("machine-keys/pc.key");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(run(&["machine", "unpair", "pc"]).status.success());
    assert!(!path.exists());
}

#[test]
fn machine_pair_says_where_to_approve_and_how_to_try_again() {
    use std::process::Command;
    let temp = barge::testing::TempDir::new("cli-pair-guide").unwrap();
    for (status, timeout, ending) in [
        ("expired", "60s", "to try again with a new code"),
        ("pending", "0s", "and do not approve the old code"),
    ] {
        let reply = format!(
            r#"{{"schema":"barge.pair-status/1","request_id":"req-1","status":"{status}"}}"#
        );
        let (port, _requests) =
            stub_paired_daemon_routes(vec![("/v1/pair/req-1", 200, reply.leak())]);
        let state = temp.folder(status).unwrap();
        let run = |args: &[&str]| {
            Command::new(env!("CARGO_BIN_EXE_barge"))
                .env("BARGE_STATE_DIR", &state)
                .args(args)
                .output()
                .unwrap()
        };
        let added = run(&[
            "machine",
            "add",
            "--name",
            "pc",
            "--hostname",
            "127.0.0.1",
            "--mac",
            "00:11:22:33:44:ff",
            "--daemon-port",
            &port.to_string(),
        ]);
        assert!(added.status.success(), "{}", stderr(&added));

        let paired = run(&["machine", "pair", "pc", "--timeout", timeout]);

        assert!(!paired.status.success());
        let shown = stdout(&paired);
        assert!(shown.contains("pairing code for pc: "), "{shown}");
        assert!(
            shown.contains("Check that pc shows the same code"),
            "{shown}"
        );
        assert!(shown.contains("\n  barged pair\n"), "{shown}");
        assert!(shown.contains(" left."), "{shown}");
        let error = stderr(&paired);
        assert!(error.contains("run `barge machine pair pc`"), "{error}");
        assert!(error.contains(ending), "{error}");
    }
}

#[test]
fn help_ignores_options_and_never_runs_the_command() {
    let fixture = Fixture::new();
    // Options before --help select by command words only: the resolve lines,
    // not the full run list.
    let resolve = fixture.run(&["run", "resolve", "--platform", "linux", "--help"]);
    assert_eq!(resolve.status.code(), Some(0), "{}", stderr(&resolve));
    let text = stdout(&resolve);
    assert!(text.contains("usage: barge run resolve"), "{text}");
    assert!(text.contains("run resolve"), "{text}");
    for other in ["run remote", "run targets", "run log", "run status"] {
        assert!(!text.contains(other), "{text} names {other}");
    }
    assert!(stderr(&resolve).is_empty(), "{}", stderr(&resolve));

    let hold = fixture.run(&["machine", "presence", "hold", "--help"]);
    assert_eq!(hold.status.code(), Some(0), "{}", stderr(&hold));
    let text = stdout(&hold);
    assert!(
        text.contains("usage: barge machine presence active"),
        "{text}"
    );
    assert!(!text.contains("machine presence hold"), "{text}");
    assert!(
        !text.contains("machine presence release"),
        "{text} names release"
    );
    assert!(stderr(&hold).is_empty(), "{}", stderr(&hold));

    let status = fixture.run(&["container", "status", "--help"]);
    assert_eq!(status.status.code(), Some(0), "{}", stderr(&status));
    let text = stdout(&status);
    assert!(text.contains("usage: barge container status"), "{text}");
    assert!(!text.contains("container release"), "{text}");
    assert!(stderr(&status).is_empty(), "{}", stderr(&status));

    // An extra positional does not run status: exit 0 with usage, and a
    // missing account stays missing.
    let missing = fixture.temp.child("missing-state");
    let output = Command::new(env!("CARGO_BIN_EXE_barge"))
        .args(["status", "anything", "--help"])
        .env("BARGE_STATE_DIR", &missing)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    assert!(
        stdout(&output).contains("usage: barge status"),
        "{}",
        stdout(&output)
    );
    assert!(stderr(&output).is_empty(), "{}", stderr(&output));
    assert!(!missing.exists(), "status ran");
}

#[test]
fn init_notice_check_and_remove_handle_retired_workflow_files() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());
    let repo = fixture.temp.folder("repo").unwrap();
    let repo_text = repo.to_str().unwrap();
    let local = repo.join("AGENTS.local.md");
    let canonical_repo = std::fs::canonicalize(&repo).unwrap();

    // `init` prints the retirement notice and creates neither AGENTS.local.md nor state.
    let notice = fixture.json(&["init", "--path", repo_text]);
    assert_eq!(notice.status.code(), Some(0), "{}", stderr(&notice));
    let notice_doc = parse_document(&notice);
    assert_eq!(notice_doc["schema"], "barge.init/1");
    assert_eq!(notice_doc["data"]["retired"], true);
    assert!(notice_doc["data"]["notice"]
        .as_str()
        .unwrap()
        .contains("barge skill install"));
    assert!(notice_doc["data"]["notice"]
        .as_str()
        .unwrap()
        .contains("barge scratch defaults"));
    assert!(!local.exists());

    // On a clean repository, `init --check` exits 0 and reports clean.
    let clean = fixture.json(&["init", "--check", "--path", repo_text]);
    assert_eq!(clean.status.code(), Some(0), "{}", stderr(&clean));
    let clean_doc = parse_document(&clean);
    assert_eq!(clean_doc["schema"], "barge.init-check/1");
    assert_eq!(clean_doc["data"]["stale"], false);

    // Seed a Barge-written AGENTS.local.md, legacy workflow binding, and AGENTS.md pointer line.
    std::fs::write(
        &local,
        "<!-- Generated by `barge init` from the resource layout. Edits to this file are replaced. -->\n",
    )
    .unwrap();
    let agents_md = repo.join("AGENTS.md");
    std::fs::write(
        &agents_md,
        "# Repo\n\n- Machine-specific scratch locations are in AGENTS.local.md, written by barge init and never committed; read it if it exists.\n",
    )
    .unwrap();
    std::fs::write(
        fixture.state.join("bindings.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema": "barge.bindings/1",
            "bindings": [{
                "consumer": canonical_repo.to_string_lossy(),
                "class": "scratch",
                "kind": "workflow",
                "target": {
                    "kind": "workflow",
                    "repository": canonical_repo,
                    "project": "repo",
                    "file": "AGENTS.local.md"
                },
                "applied": {
                    "value": fixture.mount.join("scratch/repo"),
                    "at_unix_ms": 1
                },
                "prior": { "state": "in_place" }
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    // Both `init --check` and `doctor` exit 1 and report stale without changing files.
    let stale = fixture.json(&["init", "--check", "--path", repo_text]);
    assert_eq!(stale.status.code(), Some(1), "{}", stderr(&stale));
    let stale_doc = parse_document(&stale);
    assert_eq!(stale_doc["data"]["stale"], true);
    assert_eq!(stale_doc["data"]["local_file_present"], true);
    assert_eq!(stale_doc["data"]["binding_present"], true);
    assert_eq!(stale_doc["data"]["committed_pointer_present"], true);

    let doctor = fixture.json(&["doctor"]);
    assert_eq!(doctor.status.code(), Some(1), "{}", stderr(&doctor));
    let doc = parse_document(&doctor);
    assert_eq!(doc["data"]["binding_reports"][0]["kind"], "workflow");
    assert_eq!(doc["data"]["binding_reports"][0]["state"], "stale");

    // `init --remove` deletes Barge's AGENTS.local.md and drops the workflow binding, leaving AGENTS.md intact.
    let removed = fixture.json(&["init", "--remove", "--path", repo_text]);
    assert!(removed.status.success(), "{}", stderr(&removed));
    let removed_doc = parse_document(&removed);
    assert_eq!(removed_doc["schema"], "barge.init/1");
    assert_eq!(removed_doc["data"]["removed_file"], true);
    assert_eq!(removed_doc["data"]["removed_binding"], true);
    assert!(!local.exists());
    assert!(agents_md.exists());
    assert_eq!(fixture.json(&["doctor"]).status.code(), Some(0));

    // AGENTS.md pointer line still makes `init --check` report stale until operator removes it.
    let still_stale = fixture.json(&["init", "--check", "--path", repo_text]);
    assert_eq!(still_stale.status.code(), Some(1));
    assert_eq!(
        parse_document(&still_stale)["data"]["committed_pointer_present"],
        true
    );
    std::fs::write(&agents_md, "# Repo\n").unwrap();
    assert_eq!(
        fixture
            .json(&["init", "--check", "--path", repo_text])
            .status
            .code(),
        Some(0)
    );
}

#[test]
fn json_may_trail_a_command_and_matches_the_leading_form() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());

    for command in [&["doctor"][..], &["container", "status"][..]] {
        let mut leading = vec!["--json"];
        leading.extend_from_slice(command);
        let mut trailing: Vec<&str> = command.to_vec();
        trailing.push("--json");
        let leading_output = fixture.run(&leading);
        let trailing_output = fixture.run(&trailing);
        assert_eq!(
            leading_output.status.code(),
            trailing_output.status.code(),
            "{command:?}: {} vs {}",
            stderr(&leading_output),
            stderr(&trailing_output)
        );
        assert!(
            leading_output.status.success(),
            "{command:?}: {}",
            stderr(&leading_output)
        );
        assert_eq!(
            stdout(&leading_output),
            stdout(&trailing_output),
            "{command:?}: a trailing --json prints byte-identical output"
        );
        parse_document(&trailing_output);
    }
}

#[test]
fn every_command_answers_help_without_doing_anything() {
    let fixture = Fixture::new();
    for command in [
        vec!["container", "--help"],
        vec!["container", "-h"],
        vec!["run", "resolve", "--help"],
        vec!["scratch", "--help"],
        vec!["doctor", "--help"],
        vec!["machine", "--help"],
        vec!["--help"],
        vec!["help", "container"],
    ] {
        let output = fixture.run(&command);
        assert_eq!(output.status.code(), Some(0), "{command:?}");
        assert!(
            stdout(&output).contains("usage:"),
            "{command:?} prints usage: {}",
            stdout(&output)
        );
        assert!(
            stderr(&output).is_empty(),
            "{command:?} writes nothing to stderr: {}",
            stderr(&output)
        );
    }
    let container = fixture.run(&["container", "status", "--help"]);
    assert!(
        stdout(&container).contains("container status"),
        "container help names the status verb: {}",
        stdout(&container)
    );
    let machine = fixture.run(&["machine", "--help"]);
    assert!(
        stdout(&machine).contains("machine status"),
        "machine help names the machine verbs: {}",
        stdout(&machine)
    );

    // Every other known command answers with its own usage, not the whole
    // text: its head names the command and its lines name its own verbs.
    for (command, head, own) in [
        (
            vec!["volume", "--help"],
            "usage: barge volume",
            "volume add",
        ),
        (
            vec!["layout", "--help"],
            "usage: barge layout",
            "layout show",
        ),
        (vec!["area", "--help"], "usage: barge area", "area add"),
        (vec!["root", "--help"], "usage: barge root", "root evict"),
        (vec!["bind", "--help"], "usage: barge bind", "bind undo"),
        (vec!["move", "--help"], "usage: barge move", "move --apply"),
        (
            vec!["prune", "--help"],
            "usage: barge prune",
            "prune --volume",
        ),
        (
            vec!["init", "--help"],
            "usage: barge init",
            "AGENTS.local.md",
        ),
        (vec!["status", "--help"], "usage: barge status", "--storage"),
        (
            vec!["path", "--help"],
            "usage: barge path",
            "resolve a resource",
        ),
        (
            vec!["survey", "--help"],
            "usage: barge survey",
            "classify top-level",
        ),
        (
            vec!["env", "--help"],
            "usage: barge env",
            "shell assignments",
        ),
    ] {
        let output = fixture.run(&command);
        assert_eq!(output.status.code(), Some(0), "{command:?}");
        let text = stdout(&output);
        assert!(
            text.contains(head),
            "{command:?} heads its own usage: {text}"
        );
        assert!(
            text.contains(own),
            "{command:?} names its own verbs: {text}"
        );
        assert!(
            !text.contains("usage: barge [--json] <command>"),
            "{command:?} does not print the whole usage text: {text}"
        );
        assert!(
            stderr(&output).is_empty(),
            "{command:?} writes nothing to stderr: {}",
            stderr(&output)
        );
    }

    let unknown = fixture.run(&["doctor", "--bogus"]);
    assert_eq!(unknown.status.code(), Some(2), "{}", stderr(&unknown));
    assert_eq!(stderr(&unknown), "barge: unknown option --bogus\n");
}

#[test]
fn help_uses_the_four_product_areas_and_hides_legacy_spellings() {
    let fixture = Fixture::new();
    let full = stdout(&fixture.run(&["--help"]));
    for (area, entry) in [
        ("Storage", "path <class>"),
        ("Machines", "machine list"),
        ("Work", "service start"),
        ("Network", "service forward"),
    ] {
        assert!(full.contains(&format!("\n{area}\n")), "{full}");
        let area_help = stdout(&fixture.run(&["help", &area.to_ascii_lowercase()]));
        assert!(area_help.contains(entry), "{area_help}");
        for other in ["Storage", "Machines", "Work", "Network"] {
            assert_eq!(area_help.contains(&format!("\n{other}\n")), area == other);
        }
    }
    let work = stdout(&fixture.run(&["help", "work"]));
    assert!(!work.contains("service forward"), "{work}");
    let gateway = stdout(&fixture.run(&["gateway", "--help"]));
    for entry in [
        "gateway start",
        "gateway stop",
        "gateway add",
        "gateway remove",
    ] {
        assert!(gateway.contains(entry), "{gateway}");
    }
    for hidden in [
        "--idle-stop-s",
        "--no-wake-command",
        "--no-wake-timeout",
        "gateway down",
    ] {
        assert!(!full.contains(hidden), "{full}");
    }
    let version = fixture.run(&["--version"]);
    assert!(version.status.success(), "{}", stderr(&version));
    let version_text = stdout(&version);
    let version_text = version_text.trim();
    assert!(
        version_text.starts_with(concat!("barge ", env!("CARGO_PKG_VERSION"), " ("))
            && version_text.ends_with(')'),
        "{version_text}"
    );
    let version_document = parse_document(&fixture.json(&["--version"]));
    assert_eq!(
        version_document["data"]["version"],
        env!("CARGO_PKG_VERSION")
    );
    assert!(
        version_document["data"]["commit"]
            .as_str()
            .is_some_and(|commit| !commit.is_empty()),
        "{version_document}"
    );
}

#[test]
fn scratch_new_defaults_to_24h_ttl_and_scratch_done_respects_holds() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());
    assert!(fixture
        .run(&["layout", "set", "scratch", "--volume", "Builds", "--path", "scratch",])
        .status
        .success());

    // `scratch new` without --volume or --ttl resolves the layout volume and defaults to 24h.
    let created = fixture.json(&["scratch", "new", "--project", "demo", "--label", "run"]);
    assert!(created.status.success(), "{}", stderr(&created));
    let doc = parse_document(&created);
    assert_eq!(doc["data"]["volume_name"], "Builds");
    let created_ms = doc["data"]["root"]["created_unix_ms"].as_u64().unwrap();
    let expires_ms = doc["data"]["root"]["expires_unix_ms"].as_u64().unwrap();
    let ttl_ms = expires_ms.saturating_sub(created_ms);
    assert!(
        (86_390_000..=86_400_000).contains(&ttl_ms),
        "expected ~24h default TTL, got {ttl_ms}ms"
    );
    let root_path = PathBuf::from(doc["data"]["root"]["path"].as_str().unwrap());
    let root_id = doc["data"]["root"]["id"].as_str().unwrap().to_string();
    assert!(root_path.is_dir());

    // `scratch done` respects holds via the area eviction path.
    let lock_path = root_path
        .parent()
        .unwrap()
        .join(".barge")
        .join("locks")
        .join(format!("{root_id}.lock"));
    std::fs::create_dir_all(lock_path.parent().unwrap()).unwrap();
    let hold = barge::testing::hold_path_exclusive(&lock_path).unwrap();
    let held_done = fixture.run(&["scratch", "done", root_path.to_str().unwrap()]);
    assert_eq!(held_done.status.code(), Some(1), "{}", stderr(&held_done));
    assert!(
        stderr(&held_done).contains("held"),
        "{}",
        stderr(&held_done)
    );
    assert!(root_path.exists());
    drop(hold);

    // Once released, `scratch done <path>` deletes it via area trash.
    let done = fixture.json(&["scratch", "done", root_path.to_str().unwrap()]);
    assert!(done.status.success(), "{}", stderr(&done));
    let done_doc = parse_document(&done);
    assert_eq!(done_doc["schema"], "barge.root-evicted/1");
    assert_eq!(done_doc["data"]["action"], "evicted");
    assert!(!root_path.exists());

    // `scratch done <id>` also works by root ID.
    let second = fixture.json(&["scratch", "new", "--project", "demo", "--label", "byid"]);
    assert!(second.status.success(), "{}", stderr(&second));
    let second_doc = parse_document(&second);
    let second_id = second_doc["data"]["root"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let second_path = PathBuf::from(second_doc["data"]["root"]["path"].as_str().unwrap());
    let done_by_id = fixture.run(&["scratch", "done", &second_id]);
    assert!(done_by_id.status.success(), "{}", stderr(&done_by_id));
    assert!(!second_path.exists());

    // Non-scratch area roots are refused by `scratch done`.
    assert!(fixture
        .run(&[
            "area",
            "declare",
            "--namespace",
            "oxide",
            "--name",
            "pool",
            "--volume",
            "Builds",
        ])
        .status
        .success());
    let pool_root = fixture.mount.join("oxide/pool/slot-1122334455667788");
    std::fs::create_dir_all(&pool_root).unwrap();
    std::fs::write(
        pool_root.join(".barge-root.json"),
        r#"{"schema":"barge.root/1","area":"oxide/pool","id":"1122334455667788","label":"slot","created_unix_ms":1}"#,
    )
    .unwrap();
    let non_scratch = fixture.run(&["scratch", "done", pool_root.to_str().unwrap()]);
    assert_eq!(
        non_scratch.status.code(),
        Some(1),
        "{}",
        stderr(&non_scratch)
    );
    assert!(
        stderr(&non_scratch).contains("not a scratch area"),
        "{}",
        stderr(&non_scratch)
    );
    assert!(pool_root.exists());
}

#[test]
fn scratch_defaults_and_skill_cli_round_trip_and_surface_in_status() {
    let fixture = Fixture::new();
    assert!(register(&fixture).status.success());

    // Initially status notes missing skill and unset defaults.
    let status_before = fixture.run(&["status"]);
    assert!(status_before.status.success(), "{}", stderr(&status_before));
    let human_before = stdout(&status_before);
    assert!(human_before.contains("Skill: missing"), "{human_before}");
    assert!(
        human_before.contains("Scratch defaults: not set"),
        "{human_before}"
    );

    // `scratch new --label X` works with single volume and infers project from cwd.
    let workdir = fixture.temp.folder("my-app").unwrap();
    let created = fixture
        .barge(&["--json", "scratch", "new", "--label", "smoke"])
        .current_dir(&workdir)
        .output()
        .unwrap();
    assert!(created.status.success(), "{}", stderr(&created));
    let created_doc = parse_document(&created);
    assert_eq!(created_doc["data"]["volume_name"], "Builds");
    assert_eq!(created_doc["data"]["area_key"], "scratch/my-app");

    // Register a second volume (absent RAM) and configure `scratch defaults`.
    let absent_ram = fixture.temp.child("ram-disk");
    assert!(fixture
        .run(&[
            "volume",
            "add-ram",
            "--name",
            "RAM",
            "--size",
            "1GiB",
            "--mount",
            absent_ram.to_str().unwrap(),
        ])
        .status
        .success());
    let set_def = fixture.json(&[
        "scratch",
        "defaults",
        "--volume",
        "RAM",
        "--fallback",
        "Builds",
        "--ttl",
        "12h",
    ]);
    assert!(set_def.status.success(), "{}", stderr(&set_def));
    let set_doc = parse_document(&set_def);
    assert_eq!(set_doc["schema"], "barge.scratch-defaults/1");
    assert_eq!(set_doc["data"]["defaults"]["volume"], "RAM");
    assert_eq!(set_doc["data"]["defaults"]["fallback"], "Builds");
    assert_eq!(set_doc["data"]["defaults"]["ttl_s"], 12 * 3600);

    // Install skill into fixture.home; `--check` exits 0; status shows configured defaults and stops noting missing skill.
    assert_eq!(
        fixture.run(&["skill", "install", "--check"]).status.code(),
        Some(1)
    );
    let install = fixture.json(&["skill", "install"]);
    assert!(install.status.success(), "{}", stderr(&install));
    assert_eq!(parse_document(&install)["schema"], "barge.skill/1");
    assert_eq!(
        fixture.json(&["skill", "install", "--check"]).status.code(),
        Some(0)
    );

    let status_after = fixture.run(&["status"]);
    let human_after = stdout(&status_after);
    assert!(
        human_after.contains("Scratch defaults: volume RAM, fallback Builds, ttl 12h"),
        "{human_after}"
    );
    assert!(!human_after.contains("Skill: missing"), "{human_after}");

    // Uninstall removes Barge's skill files and returns `--check` to exit 1.
    let uninstall = fixture.json(&["skill", "uninstall"]);
    assert!(uninstall.status.success(), "{}", stderr(&uninstall));
    assert_eq!(parse_document(&uninstall)["data"]["action"], "uninstalled");
    assert_eq!(
        fixture.run(&["skill", "install", "--check"]).status.code(),
        Some(1)
    );
}

#[test]
fn an_unpaired_record_for_this_machine_approves_on_the_control_socket() {
    /// One request's head, then `body` back.
    fn answer(stream: &mut (impl Read + Write), body: &str) -> String {
        let mut request = Vec::new();
        let mut byte = [0_u8; 1];
        while !request.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        String::from_utf8(request).unwrap()
    }

    let fixture = Fixture::new();
    let alias = fixture.temp.short_alias().unwrap();
    // A path no default would find: only the daemon knows it.
    let socket = alias.child("custom.sock");
    let control = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    let lan = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    register_machine(&fixture, lan.local_addr().unwrap().port());
    let location = format!(
        r#"{{"schema":"barge.control-socket/1","socket":{}}}"#,
        serde_json::to_string(&socket).unwrap()
    );
    let server = std::thread::spawn(move || {
        let asked = answer(&mut lan.accept().unwrap().0, &location);
        let approved = r#"{"schema":"barge.pair-approved/1","request_id":"req-1","client":{"id":"cid","name":"Deck","paired_at_unix_ms":1}}"#;
        let decided = answer(&mut control.accept().unwrap().0, approved);
        (asked, decided)
    });

    let approved = fixture
        .barge(&["--json", "machine", "approve", "pc", "req-1"])
        .output()
        .unwrap();
    assert!(approved.status.success(), "{}", stderr(&approved));
    assert_eq!(parse_document(&approved)["data"]["decision"], "approved");
    let (asked, decided) = server.join().unwrap();
    assert!(asked.starts_with("GET /v1/control-socket "), "{asked}");
    assert!(
        decided.starts_with("POST /v1/pair/req-1/approve "),
        "{decided}"
    );
}
