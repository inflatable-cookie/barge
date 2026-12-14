use crate::testing::publish_script;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

#[test]
fn publish_script_writes_its_exact_bytes_and_mode() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("colima");
    let body = "#!/bin/sh\n# 'quoted' 50% \\slash $dollar\nprintf '%s\\n' \"$1\"\n";

    publish_script(&program, body, 0o755).expect("publish");

    assert_eq!(fs::read_to_string(&program).expect("read"), body);
    let mode = fs::metadata(&program)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o755);
    let output = Command::new(&program).arg("first").output().expect("run");
    assert!(output.status.success(), "{:?}", output.status);
    assert_eq!(String::from_utf8_lossy(&output.stdout), "first\n");
}

#[test]
fn publish_script_replaces_a_program_and_leaves_only_it() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("colima");
    fs::write(&program, "#!/bin/sh\nexit 1\n").expect("seed program");
    fs::set_permissions(&program, fs::Permissions::from_mode(0o600)).expect("seed mode");

    publish_script(&program, "#!/bin/sh\nexit 0\n", 0o700).expect("publish");

    assert_eq!(
        fs::read_to_string(&program).expect("read"),
        "#!/bin/sh\nexit 0\n"
    );
    let mode = fs::metadata(&program)
        .expect("metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o700);
    let names: Vec<String> = fs::read_dir(dir.path())
        .expect("list")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    assert_eq!(names, ["colima"]);
}

#[test]
fn publish_script_refuses_a_missing_directory_without_publishing() {
    let dir = tempfile::tempdir().unwrap();
    let program = dir.path().join("missing/colima");

    let error = publish_script(&program, "#!/bin/sh\nexit 0\n", 0o755).expect_err("refused");

    assert!(error.to_string().contains("missing/colima"), "{error}");
    assert!(!program.exists());
    assert_eq!(fs::read_dir(dir.path()).expect("list").count(), 0);
}
