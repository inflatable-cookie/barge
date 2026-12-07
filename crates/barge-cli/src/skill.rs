use std::process::ExitCode;

use barge::{Barge, Error, Result, SkillAction, SkillReport, SkillState};
use serde_json::json;

use crate::args::{expect_no_positionals, Options};
use crate::output::document;

pub(crate) fn skill(arguments: &[String], json: bool) -> Result<ExitCode> {
    let Some(subcommand) = arguments.first().map(String::as_str) else {
        return Err(Error::usage("skill needs install or uninstall"));
    };
    let rest = &arguments[1..];
    match subcommand {
        "install" => {
            let options = Options::parse(rest, &[], &["check", "dry-run"])?;
            expect_no_positionals(&options)?;
            let check = options.flag("check");
            let dry_run = options.flag("dry-run");
            if check && dry_run {
                return Err(Error::usage(
                    "--check and --dry-run cannot be used together",
                ));
            }
            if check {
                let status = Barge::open_read_only()?.skill_check()?;
                if json {
                    document(
                        "barge.skill-check/1",
                        vec![
                            ("skill_state", json!(status.state)),
                            ("skill_dir", json!(status.skill_dir)),
                            ("claude_link", json!(status.claude_link)),
                            ("version", json!(status.version)),
                            ("installed_version", json!(status.installed_version)),
                            ("reason", json!(status.reason)),
                        ],
                    )?;
                } else {
                    match &status.reason {
                        Some(reason) => println!(
                            "skill at {}: {} ({reason})",
                            status.skill_dir.display(),
                            status.state.as_str()
                        ),
                        None => println!(
                            "skill at {}: {}",
                            status.skill_dir.display(),
                            status.state.as_str()
                        ),
                    }
                }
                return Ok(if status.state == SkillState::Current {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::from(1)
                });
            }
            let barge = if dry_run {
                Barge::open_read_only()?
            } else {
                Barge::open()?
            };
            let report = barge.skill_install(dry_run)?;
            emit_report("install", &report, json)?;
            Ok(ExitCode::SUCCESS)
        }
        "uninstall" => {
            let options = Options::parse(rest, &[], &["dry-run"])?;
            expect_no_positionals(&options)?;
            let dry_run = options.flag("dry-run");
            let barge = if dry_run {
                Barge::open_read_only()?
            } else {
                Barge::open()?
            };
            let report = barge.skill_uninstall(dry_run)?;
            emit_report("uninstall", &report, json)?;
            Ok(ExitCode::SUCCESS)
        }
        other => Err(Error::usage(format!(
            "unknown skill command {other:?} (expected install or uninstall)"
        ))),
    }
}

fn emit_report(operation: &str, report: &SkillReport, json: bool) -> Result<()> {
    if json {
        document(
            "barge.skill/1",
            vec![
                ("operation", json!(operation)),
                ("action", json!(report.action)),
                ("dry_run", json!(report.dry_run)),
                ("skill_dir", json!(report.skill_dir)),
                ("claude_link", json!(report.claude_link)),
                ("version", json!(report.version)),
            ],
        )
    } else {
        let message = match report.action {
            SkillAction::Installed => format!(
                "installed global skill at {} (Claude link {})",
                report.skill_dir.display(),
                report.claude_link.display()
            ),
            SkillAction::Updated => format!(
                "updated global skill at {} (Claude link {})",
                report.skill_dir.display(),
                report.claude_link.display()
            ),
            SkillAction::Unchanged => {
                format!("global skill at {} is current", report.skill_dir.display())
            }
            SkillAction::WouldInstall => format!(
                "would install global skill at {} (Claude link {})",
                report.skill_dir.display(),
                report.claude_link.display()
            ),
            SkillAction::WouldUpdate => format!(
                "would update global skill at {} (Claude link {})",
                report.skill_dir.display(),
                report.claude_link.display()
            ),
            SkillAction::Uninstalled => format!(
                "uninstalled global skill from {}",
                report.skill_dir.display()
            ),
            SkillAction::Absent => {
                format!("no Barge-owned skill at {}", report.skill_dir.display())
            }
            SkillAction::WouldUninstall => format!(
                "would uninstall global skill from {}",
                report.skill_dir.display()
            ),
        };
        println!("{message}");
        Ok(())
    }
}
