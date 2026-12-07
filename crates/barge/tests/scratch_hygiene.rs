//! Account scratch defaults and global Barge skill installation/maintenance tests.
//! All tests use temporary `TempDir` roots and temporary `HOME` folders only.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use barge::testing::TempDir;
use barge::{
    default_scratch_project, Barge, ErrorKind, FakeOs, MaintainOptions, ManualClock,
    RamRegistration, ScratchDefaults, SkillAction, SkillState, VolumeRegistration,
    DEFAULT_SCRATCH_TTL,
};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn defaults_resolution_single_volume_overrides_git_project_and_fallback() {
    let temp = TempDir::new("scratch-defaults").unwrap();
    let state = temp.folder("state").unwrap();
    let home = temp.folder("home").unwrap();
    let stash = temp.folder("Stash").unwrap();
    let extra = temp.folder("Archive").unwrap();

    let os = Arc::new(FakeOs::new());
    os.add_volume(
        &stash,
        Some("11111111-1111-1111-1111-111111111111"),
        50 << 30,
    );
    os.add_volume(
        &extra,
        Some("22222222-2222-2222-2222-222222222222"),
        50 << 30,
    );

    let clock = Arc::new(ManualClock::new(10_000_000_000));
    let barge = Barge::open_with(&state, os.clone(), clock.clone())
        .unwrap()
        .with_home(&home);

    // 0 registered volumes without defaults -> refuses with one-line hint naming `barge scratch defaults`.
    let zero_err = barge.scratch_default("app", "run", None).unwrap_err();
    assert_eq!(zero_err.kind(), ErrorKind::Refused);
    assert!(
        zero_err.message().contains("barge scratch defaults"),
        "{}",
        zero_err.message()
    );

    // 1 registered volume without defaults -> automatically uses that single volume and 24h TTL.
    barge
        .register_volume(VolumeRegistration::new("Stash", &stash).floor_bytes(0))
        .unwrap();
    let (single_scratch, single_root) = barge.scratch_default("myproj", "one-vol", None).unwrap();
    assert_eq!(single_scratch.area().volume().name(), "Stash");
    assert_eq!(
        single_root.expires_unix_ms,
        Some(10_000_000_000 + DEFAULT_SCRATCH_TTL.as_millis() as u64)
    );

    // Register a second disk volume: now without defaults it refuses with the hint naming the verb.
    barge
        .register_volume(VolumeRegistration::new("Archive", &extra).floor_bytes(0))
        .unwrap();
    let multi_err = barge
        .scratch_default("myproj", "ambiguous", None)
        .unwrap_err();
    assert_eq!(multi_err.kind(), ErrorKind::Refused);
    assert!(
        multi_err.message().contains("barge scratch defaults"),
        "{}",
        multi_err.message()
    );

    // Register an absent RAM volume so defaults preferring RAM fall back to Stash.
    let absent_ram = temp.child("absent-ram");
    barge
        .register_ram_volume(RamRegistration {
            name: "RAM".into(),
            size_bytes: 2 * 1024 * 1024 * 1024,
            mount: Some(absent_ram),
            reserve_bytes: None,
        })
        .unwrap();

    // Configure defaults: RAM preferred, Stash fallback, 12h default TTL.
    let saved = barge
        .set_scratch_defaults(ScratchDefaults {
            schema: None,
            volume: Some("RAM".into()),
            fallback: Some("Stash".into()),
            ttl_s: Some(12 * 3600),
            extra: Default::default(),
        })
        .unwrap();
    assert_eq!(saved.volume.as_deref(), Some("RAM"));
    assert_eq!(saved.fallback.as_deref(), Some("Stash"));
    assert_eq!(saved.ttl_s, Some(12 * 3600));

    // When RAM is absent, `scratch_default` falls back to Stash and applies configured 12h TTL.
    let (fb_scratch, fb_root) = barge
        .scratch_default("myproj", "fallback-hit", None)
        .unwrap();
    assert_eq!(fb_scratch.area().volume().name(), "Stash");
    assert_eq!(
        fb_root.expires_unix_ms,
        Some(10_000_000_000 + 12 * 3600 * 1000)
    );

    // Switch defaults to Stash (with Archive fallback and 6h TTL) and verify git-toplevel
    // project inference from a nested subdirectory and cwd fallback outside a repository.
    let disk_defaults = ScratchDefaults {
        schema: None,
        volume: Some("Stash".into()),
        fallback: Some("Archive".into()),
        ttl_s: Some(6 * 3600),
        extra: Default::default(),
    };
    barge.set_scratch_defaults(disk_defaults).unwrap();

    let repo = temp.folder("awesome-repo").unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    let nested = repo.join("crates/sub");
    fs::create_dir_all(&nested).unwrap();
    assert_eq!(default_scratch_project(&nested).unwrap(), "awesome-repo");

    let outside = temp.folder("plain-folder").unwrap();
    assert_eq!(default_scratch_project(&outside).unwrap(), "plain-folder");

    // `scratch_new` resolves project from git subdir, uses default volume (Stash) and default TTL (6h),
    // and allows explicit `--volume`, `--project`, and `--ttl` overrides.
    let (inferred_scratch, inferred_root) = barge
        .scratch_new(None, None, None, "auto", None, Some(&nested))
        .unwrap();
    assert_eq!(inferred_scratch.area().record().name, "awesome-repo");
    assert_eq!(inferred_scratch.area().volume().name(), "Stash");
    assert_eq!(
        inferred_root.expires_unix_ms,
        Some(10_000_000_000 + 6 * 3600 * 1000)
    );

    let (overridden_scratch, overridden_root) = barge
        .scratch_new(
            Some("Archive"),
            None,
            Some("custom"),
            "override",
            Some(Duration::from_secs(90)),
            Some(&nested),
        )
        .unwrap();
    assert_eq!(overridden_scratch.area().record().name, "custom");
    assert_eq!(overridden_scratch.area().volume().name(), "Archive");
    assert_eq!(
        overridden_root.expires_unix_ms,
        Some(10_000_000_000 + 90_000)
    );
}

#[test]
fn scratch_project_uses_the_common_git_directory() {
    let temp = TempDir::new("scratch-common-git-dir").unwrap();
    let main = temp.folder("main-checkout").unwrap();
    git(&main, &["init", "--quiet", "-b", "main"]);
    git(
        &main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            "initial",
        ],
    );

    assert_eq!(default_scratch_project(&main).unwrap(), "main-checkout");

    let worktree = temp.child("agents-wt");
    git(
        &main,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            "agent-branch",
            worktree.to_str().unwrap(),
        ],
    );
    assert_eq!(default_scratch_project(&worktree).unwrap(), "main-checkout");

    let nested = worktree.join("crates/barge/src");
    fs::create_dir_all(&nested).unwrap();
    assert_eq!(default_scratch_project(&nested).unwrap(), "main-checkout");

    let bare = temp.child("barge.git");
    git(
        temp.path(),
        &["init", "--quiet", "--bare", bare.to_str().unwrap()],
    );
    let seed = temp.folder("seed").unwrap();
    git(&seed, &["init", "--quiet", "-b", "main"]);
    git(
        &seed,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.test",
            "commit",
            "--allow-empty",
            "--quiet",
            "-m",
            "initial",
        ],
    );
    git(&seed, &["push", "--quiet", bare.to_str().unwrap(), "main"]);

    let bare_worktree = temp.child("bare-worktree");
    git(
        &bare,
        &[
            "worktree",
            "add",
            "--quiet",
            bare_worktree.to_str().unwrap(),
            "main",
        ],
    );
    assert_eq!(default_scratch_project(&bare).unwrap(), "barge");
    assert_eq!(default_scratch_project(&bare_worktree).unwrap(), "barge");

    let outside = temp.folder("plain-folder").unwrap();
    assert_eq!(default_scratch_project(&outside).unwrap(), "plain-folder");
}

#[test]
fn skill_content_is_general_and_under_sixty_lines() {
    let lines = barge::SKILL_CONTENT.lines().count();
    assert!(lines <= 60, "SKILL.md too long: {lines} lines");
    assert!(barge::SKILL_CONTENT.contains("barge scratch new --label"));
    assert!(barge::SKILL_CONTENT.contains("barge scratch done <path>"));
    assert!(barge::SKILL_CONTENT.contains("barge help"));
    for forbidden in [
        "/Volumes/",
        "Stash",
        "RAM",
        "Builds",
        "nucleus",
        "oxide",
        "effigy",
    ] {
        assert!(
            !barge::SKILL_CONTENT.contains(forbidden),
            "SKILL.md must stay generic, found {forbidden:?}"
        );
    }
}

#[test]
fn skill_install_uninstall_foreign_protection_and_maintain_refresh() {
    let temp = TempDir::new("skill-lifecycle").unwrap();
    let state = temp.folder("state").unwrap();
    let home = temp.folder("home").unwrap();

    let barge = Barge::open_with(
        &state,
        Arc::new(FakeOs::new()),
        Arc::new(ManualClock::new(100)),
    )
    .unwrap()
    .with_home(&home);

    // 1. Missing initially; `maintain` never installs a missing skill.
    assert_eq!(barge.skill_check().unwrap().state, SkillState::Missing);
    let maintain_missing = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(!maintain_missing.skill_refreshed);
    assert_eq!(barge.skill_check().unwrap().state, SkillState::Missing);

    // 2. Fresh install creates ~/.agents/skills/barge/{SKILL.md,.barge-skill.json} and ~/.claude/skills/barge symlink.
    let installed = barge.skill_install(false).unwrap();
    assert_eq!(installed.action, SkillAction::Installed);
    let skill_dir = home.join(".agents/skills/barge");
    let claude_link = home.join(".claude/skills/barge");
    assert_eq!(
        fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        barge::SKILL_CONTENT
    );
    assert!(skill_dir.join(".barge-skill.json").is_file());
    assert!(fs::symlink_metadata(&claude_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        fs::canonicalize(&claude_link).unwrap(),
        fs::canonicalize(&skill_dir).unwrap()
    );
    assert_eq!(barge.skill_check().unwrap().state, SkillState::Current);

    // Second install is a no-op (`Unchanged`).
    assert_eq!(
        barge.skill_install(false).unwrap().action,
        SkillAction::Unchanged
    );

    // 3. Modified Barge-owned copy is detected as `Stale`; `maintain` refreshes it.
    fs::write(skill_dir.join("SKILL.md"), "# older embedded skill\n").unwrap();
    let check_stale = barge.skill_check().unwrap();
    assert_eq!(check_stale.state, SkillState::Stale);
    let maintained = barge.maintain(MaintainOptions::new()).unwrap();
    assert!(maintained.skill_refreshed);
    assert_eq!(barge.skill_check().unwrap().state, SkillState::Current);
    assert_eq!(
        fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        barge::SKILL_CONTENT
    );

    // 4. Uninstall removes Barge-written files + symlink while leaving extra foreign files untouched.
    fs::write(skill_dir.join("user-notes.md"), "keep me").unwrap();
    let uninstalled = barge.skill_uninstall(false).unwrap();
    assert_eq!(uninstalled.action, SkillAction::Uninstalled);
    assert!(!skill_dir.join("SKILL.md").exists());
    assert!(!skill_dir.join(".barge-skill.json").exists());
    assert!(fs::symlink_metadata(&claude_link).is_err());
    assert_eq!(
        fs::read_to_string(skill_dir.join("user-notes.md")).unwrap(),
        "keep me"
    );
    fs::remove_dir_all(&skill_dir).unwrap();

    // 5. Foreign directory/file without marker is refused by install, untouched by maintain and uninstall.
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(skill_dir.join("SKILL.md"), "custom skill").unwrap();
    assert_eq!(barge.skill_check().unwrap().state, SkillState::Foreign);
    assert_eq!(
        barge.skill_install(false).unwrap_err().kind(),
        ErrorKind::Refused
    );
    assert_eq!(
        fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        "custom skill"
    );
    assert!(
        !barge
            .maintain(MaintainOptions::new())
            .unwrap()
            .skill_refreshed
    );
    let foreign_uninstall = barge.skill_uninstall(false).unwrap();
    assert_eq!(foreign_uninstall.action, SkillAction::Absent);
    assert_eq!(
        fs::read_to_string(skill_dir.join("SKILL.md")).unwrap(),
        "custom skill"
    );
    fs::remove_dir_all(&skill_dir).unwrap();

    // 6. Foreign Claude symlink pointing elsewhere is refused by install and untouched by uninstall.
    let other_skill = temp.folder("other-skill").unwrap();
    fs::create_dir_all(claude_link.parent().unwrap()).unwrap();
    symlink(&other_skill, &claude_link).unwrap();
    assert_eq!(barge.skill_check().unwrap().state, SkillState::Foreign);
    assert_eq!(
        barge.skill_install(false).unwrap_err().kind(),
        ErrorKind::Refused
    );
    assert!(!skill_dir.exists());
    assert_eq!(
        fs::canonicalize(&claude_link).unwrap(),
        fs::canonicalize(&other_skill).unwrap()
    );
    let _ = barge.skill_uninstall(false).unwrap();
    assert!(fs::symlink_metadata(&claude_link).is_ok());
}
