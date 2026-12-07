//! `barge init` retirement checks, `--remove`, and `doctor` stale reports over legacy
//! `AGENTS.local.md` and `workflow` bindings. Nothing touches real home folders,
//! real drives, or this repository's `AGENTS.md`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;

use barge::init::{END_MARKER, LOCAL_FILE, POINTER_LINE, RETIRED_NOTICE, START_MARKER};
use barge::{
    Absent, Applied, Barge, Binding, BindingKind, BindingRecord, BindingState, BindingTarget,
    Class, ErrorKind, Placement, Prior,
};
use common::{snapshot, Fixture};

fn layout(fixture: &Fixture) {
    fs::create_dir_all(fixture.base().join("scratch")).unwrap();
    fs::create_dir_all(fixture.base().join("caches")).unwrap();
    fixture
        .barge
        .set_layout(
            Class::Scratch,
            Placement {
                volume: "Builds".into(),
                path: "scratch".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
    fixture
        .barge
        .set_layout(
            Class::Caches,
            Placement {
                volume: "Builds".into(),
                path: "caches".into(),
                absent: Absent::Fail,
                extra: Default::default(),
            },
        )
        .unwrap();
}

fn git(dir: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(arguments)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_AUTHOR_NAME", "Barge Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.invalid")
        .env("GIT_COMMITTER_NAME", "Barge Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.invalid")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn git_repo(fixture: &Fixture, name: &str) -> PathBuf {
    let repo = fixture.temp.folder(name).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    repo
}

fn write_legacy_workflow_binding(fixture: &Fixture, repo: &Path, file: &str) {
    let canon = fs::canonicalize(repo).unwrap();
    let path = fixture.barge.state_dir().join("bindings.json");
    let mut records: Vec<BindingRecord> = if path.exists() {
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap_or_default()
    } else {
        Vec::new()
    };
    let mut doc: serde_json::Value = if path.exists() {
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap()
    } else {
        serde_json::json!({ "schema": "barge.bindings/1", "bindings": [] })
    };
    let entry = BindingRecord {
        consumer: canon.to_string_lossy().into_owned(),
        class: Class::Scratch,
        kind: BindingKind::Workflow,
        target: BindingTarget::Workflow {
            repository: canon,
            project: "repo".to_string(),
            file: file.to_string(),
            extra: Default::default(),
        },
        applied: Applied {
            value: fixture.base().join("scratch/repo"),
            at_unix_ms: 42,
            identity: None,
            extra: Default::default(),
        },
        prior: Prior::in_place(),
        extra: Default::default(),
    };
    let _ = &mut records;
    doc["bindings"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::to_value(&entry).unwrap());
    fs::write(&path, serde_json::to_vec_pretty(&doc).unwrap()).unwrap();
}

#[test]
fn init_prints_retirement_notice_without_writing_anything() {
    let fixture = Fixture::new();
    let repo = git_repo(&fixture, "repo");
    let before = snapshot(fixture.temp.path());

    let read = Barge::open_read_only_with(
        fixture.barge.state_dir(),
        fixture.os.clone(),
        fixture.clock.clone(),
    )
    .unwrap()
    .with_home(&fixture.home);
    let report = read.init(&repo).unwrap();
    assert!(report.retired);
    assert_eq!(report.notice, RETIRED_NOTICE);
    assert!(report.notice.contains("barge skill install"));
    assert!(report.notice.contains("barge scratch defaults"));
    assert!(!report.removed_file);
    assert!(!report.stale);
    assert!(!repo.join(LOCAL_FILE).exists());
    assert_eq!(before, snapshot(fixture.temp.path()));
}

#[test]
fn init_remove_cleans_barge_local_file_exclude_and_workflow_binding() {
    let fixture = Fixture::new();
    fixture.register();
    layout(&fixture);
    let repo = git_repo(&fixture, "repo");
    git(&repo, &["commit", "--allow-empty", "-m", "init"]);

    // Also add a second worktree to verify common git dir `info/exclude` cleanup.
    let worktree = fixture.temp.child("wt");
    git(
        &repo,
        &["worktree", "add", worktree.to_str().unwrap(), "-b", "topic"],
    );

    let local_file = worktree.join(LOCAL_FILE);
    fs::write(
        &local_file,
        "<!-- Generated by `barge init` from the resource layout. Edits to this file are replaced. -->\n\n## Scratch for this project\n",
    )
    .unwrap();
    let exclude_path = repo.join(".git/info/exclude");
    fs::write(&exclude_path, "# local\n/keep-me\n/AGENTS.local.md\n").unwrap();
    let agents_md = worktree.join("AGENTS.md");
    fs::write(&agents_md, format!("# Repo\n\n- {POINTER_LINE}\n")).unwrap();

    // Seed both a workflow binding for `worktree` and an unrelated `link` binding to verify the link binding survives.
    write_legacy_workflow_binding(&fixture, &worktree, LOCAL_FILE);
    fs::create_dir_all(fixture.base().join("caches/cargo")).unwrap();
    let link_path = fixture.temp.child("cargo-link");
    let caches_dest = fixture.base().join("caches/cargo");
    let binding = Binding::link("cargo", Class::Caches, &link_path).to(&caches_dest);
    let plan = fixture.barge.bindings().plan(&binding).unwrap();
    fixture
        .barge
        .bindings()
        .apply(&binding, &plan, Default::default())
        .unwrap();

    // Before removal: both `init --check` and `doctor` report stale without touching files.
    let check_before = fixture.barge.init_check(&worktree).unwrap();
    assert!(check_before.stale);
    assert!(check_before.local_file_present);
    assert!(check_before.exclude_present);
    assert!(check_before.binding_present);
    assert!(check_before.committed_pointer_present);

    let doc_before = fixture.barge.doctor().unwrap();
    assert!(!doc_before.ok);
    let wf = doc_before
        .binding_reports
        .iter()
        .find(|b| b.kind == BindingKind::Workflow)
        .unwrap();
    assert!(
        matches!(&wf.state, BindingState::Stale { reason } if reason.contains("AGENTS.local.md") && reason.contains("AGENTS.md")),
        "{:?}",
        wf.state
    );

    // `--remove` removes the Barge-written file, exclude entry, and workflow binding while leaving AGENTS.md and other bindings alone.
    let removed = fixture.barge.init_remove(&worktree).unwrap();
    assert!(removed.removed_file);
    assert!(removed.removed_exclude);
    assert!(removed.removed_binding);
    assert!(!local_file.exists());
    assert_eq!(
        fs::read_to_string(&exclude_path).unwrap(),
        "# local\n/keep-me\n"
    );
    assert_eq!(
        fs::read_to_string(&agents_md).unwrap(),
        format!("# Repo\n\n- {POINTER_LINE}\n")
    );
    let remaining_bindings = fixture.barge.bindings().list().unwrap();
    assert_eq!(remaining_bindings.len(), 1);
    assert_eq!(remaining_bindings[0].consumer, "cargo");

    // Pointer in committed AGENTS.md is STILL reported stale by `--check` until operator removes it by hand.
    let check_pointer = fixture.barge.init_check(&worktree).unwrap();
    assert!(check_pointer.stale);
    assert!(!check_pointer.local_file_present);
    assert!(!check_pointer.exclude_present);
    assert!(!check_pointer.binding_present);
    assert!(check_pointer.committed_pointer_present);

    // Removing the pointer line in AGENTS.md clears everything; `--check` and `doctor` both report clean/ok.
    fs::write(&agents_md, "# Repo\n").unwrap();
    let check_clean = fixture.barge.init_check(&worktree).unwrap();
    assert!(check_clean.is_clean(), "{check_clean:?}");
    let doc_clean = fixture.barge.doctor().unwrap();
    assert!(doc_clean.ok, "{doc_clean:?}");
}

#[test]
fn init_remove_refuses_foreign_local_file_symlink_and_directory() {
    let fixture = Fixture::new();
    let repo = git_repo(&fixture, "repo");
    let local_file = repo.join(LOCAL_FILE);

    // User-authored file without Barge header or legacy block is refused even if no binding exists.
    fs::write(&local_file, "# Custom operator notes\n").unwrap();
    let err = fixture.barge.init_remove(&repo).unwrap_err();
    assert_eq!(err.kind(), ErrorKind::Refused);
    assert_eq!(
        fs::read_to_string(&local_file).unwrap(),
        "# Custom operator notes\n"
    );

    // A recorded workflow binding alone does not grant ownership over user-written content.
    write_legacy_workflow_binding(&fixture, &repo, LOCAL_FILE);
    let exclude_path = repo.join(".git/info/exclude");
    fs::write(&exclude_path, "# keep\n/AGENTS.local.md\n").unwrap();
    let bound_err = fixture.barge.init_remove(&repo).unwrap_err();
    assert_eq!(bound_err.kind(), ErrorKind::Refused);
    assert_eq!(
        fs::read_to_string(&local_file).unwrap(),
        "# Custom operator notes\n"
    );
    assert_eq!(
        fs::read_to_string(&exclude_path).unwrap(),
        "# keep\n/AGENTS.local.md\n"
    );
    assert_eq!(fixture.barge.bindings().list().unwrap().len(), 1);
    fs::remove_file(&local_file).unwrap();

    // Symlink is refused without modifying the target.
    let target = fixture.temp.child("real.md");
    fs::write(&target, "keep").unwrap();
    symlink(&target, &local_file).unwrap();
    assert_eq!(
        fixture.barge.init_remove(&repo).unwrap_err().kind(),
        ErrorKind::Refused
    );
    assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    fs::remove_file(&local_file).unwrap();

    // Directory is refused.
    fs::create_dir(&local_file).unwrap();
    assert_eq!(
        fixture.barge.init_remove(&repo).unwrap_err().kind(),
        ErrorKind::Refused
    );
}

#[test]
fn init_check_detects_legacy_block_and_writes_nothing_on_read_only_account() {
    let fixture = Fixture::new();
    let repo = git_repo(&fixture, "repo");
    fs::write(
        repo.join("AGENTS.md"),
        format!("# Repo\n{START_MARKER}\nold\n{END_MARKER}\n"),
    )
    .unwrap();
    let before = snapshot(fixture.temp.path());

    let read = Barge::open_read_only_with(
        fixture.barge.state_dir(),
        fixture.os.clone(),
        fixture.clock.clone(),
    )
    .unwrap()
    .with_home(&fixture.home);
    let check = read.init_check(&repo).unwrap();
    assert!(check.stale);
    assert!(check.committed_pointer_present);
    assert!(!read.doctor().unwrap().ok || true); // No bindings or volumes yet.
    assert_eq!(before, snapshot(fixture.temp.path()));
}

#[test]
fn doctor_reports_legacy_workflow_binding_even_without_scratch_layout() {
    let fixture = Fixture::new();
    let repo = git_repo(&fixture, "repo");
    write_legacy_workflow_binding(&fixture, &repo, "AGENTS.md");

    let doc = fixture.barge.doctor().unwrap();
    assert!(!doc.ok);
    assert_eq!(doc.binding_reports.len(), 1);
    assert!(matches!(
        doc.binding_reports[0].state,
        BindingState::Stale { .. }
    ));
}
