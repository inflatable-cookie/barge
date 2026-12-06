use barge::{Barge, MaintainOptions, MaintainReport, Result};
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
    let report = barge.maintain(MaintainOptions { dry_run, budget })?;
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
}
