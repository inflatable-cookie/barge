use std::process::ExitCode;
use std::time::Duration;

use barge::{
    Barge, MaintainConfig, MaintainOptions, MaintainReport, Result, StragglerAction,
    StragglerInspection,
};
use serde_json::json;

use crate::args::{expect_no_positionals, positive_duration, Options};
use crate::human::format_size;
use crate::output::document;

mod schedule;

pub(crate) fn maintain(arguments: &[String], json: bool) -> Result<ExitCode> {
    match arguments.first().map(String::as_str) {
        Some("install") => {
            schedule::run(true, &arguments[1..], json)?;
            return Ok(ExitCode::SUCCESS);
        }
        Some("uninstall") => {
            schedule::run(false, &arguments[1..], json)?;
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }

    let options = Options::parse(arguments, &["budget"], &["dry-run"])?;
    expect_no_positionals(&options)?;
    let dry_run = options.flag("dry-run");
    let budget_override = options
        .get("budget")
        .map(|text| positive_duration("budget", &text))
        .transpose()?;

    let barge = if dry_run {
        Barge::open_read_only()?
    } else {
        Barge::open()?
    };
    let config = barge.maintain_config()?;
    let budget = selected_budget(&config, budget_override)?;
    let report = barge.maintain(MaintainOptions::new().dry_run(dry_run).budget(budget))?;
    if json {
        document("barge.maintain/1", vec![("maintain", json!(report))])?;
    } else {
        print_maintain(&report);
    }
    Ok(if report.entry_error.is_some() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn selected_budget(config: &MaintainConfig, override_budget: Option<Duration>) -> Result<Duration> {
    let budget = override_budget
        .or_else(|| config.budget_s.map(Duration::from_secs))
        .unwrap_or(barge::DEFAULT_MAINTAIN_BUDGET);
    if budget.is_zero() {
        return Err(barge::Error::usage("maintain budget must be positive"));
    }
    if budget > barge::MAX_MAINTAIN_BUDGET {
        let field = if override_budget.is_some() {
            "--budget"
        } else {
            "budget_s"
        };
        return Err(barge::Error::usage(format!(
            "{field} must not exceed {} seconds (50 minutes)",
            barge::MAX_MAINTAIN_BUDGET.as_secs()
        )));
    }
    Ok(budget)
}

fn print_maintain(report: &MaintainReport) {
    let verb = if report.dry_run {
        "would reclaim"
    } else {
        "reclaimed"
    };
    for swept in &report.deleted {
        println!(
            "{verb} {} ({})",
            swept.path.display(),
            format_size(swept.bytes)
        );
    }
    for straggler in &report.stragglers {
        let size = if straggler.bytes_approximate {
            format!("at least {}", format_size(straggler.bytes))
        } else {
            format_size(straggler.bytes)
        };
        let inspection = match straggler.inspection {
            StragglerInspection::Full => "full walk",
            StragglerInspection::Sample => "sample",
            StragglerInspection::Incomplete => "unfinished walk",
            StragglerInspection::Skipped => "skipped walk",
        };
        match straggler.action {
            StragglerAction::Reported => println!(
                "straggler {} ({}, untouched {} s; {inspection}; report-only)",
                straggler.path.display(),
                size,
                straggler.age_s
            ),
            StragglerAction::WouldDelete => println!(
                "would remove straggler {} ({}, untouched {} s; {inspection})",
                straggler.path.display(),
                size,
                straggler.age_s
            ),
            StragglerAction::Deleted => {}
            StragglerAction::Pending => println!(
                "straggler cleanup pending {} ({size}; {inspection})",
                straggler.path.display()
            ),
            StragglerAction::Kept => println!(
                "kept straggler {} ({}, untouched {} s; {inspection})",
                straggler.path.display(),
                size,
                straggler.age_s
            ),
        }
    }
    for decision in &report.straggler_decisions {
        if decision.disposition == barge::StragglerDisposition::Fresh {
            let inspection = match decision.inspection {
                StragglerInspection::Full => "full walk",
                StragglerInspection::Sample => "sample",
                StragglerInspection::Incomplete => "unfinished walk",
                StragglerInspection::Skipped => "skipped walk",
            };
            println!(
                "kept active straggler {} ({inspection})",
                decision.path.display()
            );
        }
    }
    for excluded in &report.excluded {
        println!(
            "excluded {} (rule {})",
            excluded.path.display(),
            excluded.rule
        );
    }
    for kept in &report.kept {
        println!("kept {}: {}", kept.path.display(), kept.reason);
    }
    let noun = if report.reclaimed_entries == 1 {
        "entry"
    } else {
        "entries"
    };
    let suffix = completion_suffix(
        report.complete,
        report.dry_run,
        report.entry_error.as_deref(),
    );
    println!(
        "{verb} {} in {} {noun}{suffix}",
        format_size(report.reclaimed_bytes),
        report.reclaimed_entries
    );
    let reported: Vec<_> = report
        .stragglers
        .iter()
        .filter(|item| item.action != StragglerAction::Deleted)
        .collect();
    if !reported.is_empty() {
        let total_bytes: u64 = reported.iter().map(|item| item.bytes).sum();
        let total_approximate = reported.iter().any(|item| item.bytes_approximate);
        let total_size = if total_approximate {
            format!("at least {}", format_size(total_bytes))
        } else {
            format_size(total_bytes)
        };
        let straggler_noun = if reported.len() == 1 {
            "straggler"
        } else {
            "stragglers"
        };
        let scan = match (report.straggler_scan_incomplete, report.dry_run) {
            (true, true) => " (partial scan)",
            (true, false) => " (partial scan; will resume)",
            (false, _) => "",
        };
        println!(
            "found {} {straggler_noun} ({}) ({} mode){scan}",
            reported.len(),
            total_size,
            report.straggler_mode.as_str()
        );
    } else if report.straggler_scan_incomplete {
        if report.dry_run {
            println!("straggler scan incomplete (paused)");
        } else {
            println!("straggler scan incomplete (paused); will resume");
        }
    }
    if report.skill_refreshed {
        println!("refreshed global barge skill");
    }
}

fn completion_suffix(complete: bool, dry_run: bool, entry_error: Option<&str>) -> String {
    if let Some(error) = entry_error {
        return format!(" (failed: {error})");
    }
    match (complete, dry_run) {
        (true, _) => String::new(),
        // Only an actual deadline pause says "paused".
        (false, true) => " (paused at time limit)".to_string(),
        (false, false) => " (paused at time limit; will resume)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{completion_suffix, selected_budget};
    use barge::MaintainConfig;

    #[test]
    fn failure_suffix_names_the_error_and_only_a_deadline_pause_says_paused() {
        assert_eq!(
            completion_suffix(false, false, Some("cannot create the trash")),
            " (failed: cannot create the trash)"
        );
        assert_eq!(
            completion_suffix(false, true, Some("cannot create the trash")),
            " (failed: cannot create the trash)"
        );
        assert_eq!(
            completion_suffix(false, false, None),
            " (paused at time limit; will resume)"
        );
        assert_eq!(
            completion_suffix(false, true, None),
            " (paused at time limit)"
        );
        assert_eq!(completion_suffix(true, false, None), "");
    }

    #[test]
    fn configured_budget_applies_and_flag_overrides_it() {
        let config = MaintainConfig {
            budget_s: Some(900),
            ..MaintainConfig::default()
        };
        assert_eq!(
            selected_budget(&config, None).unwrap(),
            Duration::from_secs(900)
        );
        assert_eq!(
            selected_budget(&config, Some(Duration::from_secs(60))).unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(
            selected_budget(&MaintainConfig::default(), None).unwrap(),
            barge::DEFAULT_MAINTAIN_BUDGET
        );
    }

    #[test]
    fn refuses_budgets_that_can_overlap_the_hourly_schedule() {
        let config = MaintainConfig {
            budget_s: Some(barge::MAX_MAINTAIN_BUDGET.as_secs() + 1),
            ..MaintainConfig::default()
        };
        let error = selected_budget(&config, None).unwrap_err();
        assert!(error.to_string().contains("budget_s"));

        let error = selected_budget(
            &MaintainConfig::default(),
            Some(barge::MAX_MAINTAIN_BUDGET + Duration::from_secs(1)),
        )
        .unwrap_err();
        assert!(error.to_string().contains("--budget"));
    }
}
