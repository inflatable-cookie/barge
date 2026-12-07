use barge::{Barge, MaintainOptions, MaintainReport, Result, StragglerAction, StragglerInspection};
use serde_json::json;

use crate::args::{expect_no_positionals, positive_duration, Options};
use crate::human::format_size;
use crate::output::document;

mod schedule;

pub(crate) fn maintain(arguments: &[String], json: bool) -> Result<()> {
    match arguments.first().map(String::as_str) {
        Some("install") => return schedule::run(true, &arguments[1..], json),
        Some("uninstall") => return schedule::run(false, &arguments[1..], json),
        _ => {}
    }

    let options = Options::parse(arguments, &["budget"], &["dry-run"])?;
    expect_no_positionals(&options)?;
    let dry_run = options.flag("dry-run");
    let budget = options
        .get("budget")
        .map(|text| positive_duration("budget", &text))
        .transpose()?
        .unwrap_or(barge::DEFAULT_MAINTAIN_BUDGET);

    let barge = if dry_run {
        Barge::open_read_only()?
    } else {
        Barge::open()?
    };
    let report = barge.maintain(MaintainOptions::new().dry_run(dry_run).budget(budget))?;
    if json {
        document("barge.maintain/1", vec![("maintain", json!(report))])?;
    } else {
        print_maintain(&report);
    }
    Ok(())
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
    let suffix = match (report.complete, report.dry_run) {
        (true, _) => "",
        (false, true) => " (paused at time limit)",
        (false, false) => " (paused at time limit; will resume)",
    };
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
