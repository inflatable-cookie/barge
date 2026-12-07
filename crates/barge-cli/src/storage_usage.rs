use barge::{Barge, Result, UsageCache, UsageEntry, VolumeSpec, VolumeUsage};
use serde_json::{json, Value};

use crate::args::{expect_no_positionals, Options};
use crate::human::{age_text, format_size, now_unix_ms};
use crate::output::document;

pub(crate) fn usage(arguments: &[String], json_output: bool) -> Result<()> {
    let options = Options::parse(arguments, &["volume"], &[])?;
    expect_no_positionals(&options)?;
    let barge = Barge::open_read_only()?;
    let volumes = match options.values.get("volume") {
        Some(name) => vec![barge.volume(name)?],
        None => barge.volumes()?,
    };
    let cache = barge.usage()?;
    let now = now_unix_ms();
    if json_output {
        let volumes: Vec<_> = volumes
            .iter()
            .map(|volume| {
                json!({
                    "name": volume.name(),
                    "measurement": cached(&cache, volume.spec())
                        .map(|usage| measurement_json(usage, now, usize::MAX)),
                })
            })
            .collect();
        return document("barge.usage/1", vec![("breakdown", json!(volumes))]);
    }
    if volumes.is_empty() {
        println!("no volumes registered");
    }
    for volume in &volumes {
        let Some(usage) = cached(&cache, volume.spec()) else {
            println!("{}: usage not measured yet", volume.name());
            continue;
        };
        println!(
            "{}: {} used, {} free (sampled {})",
            usage.name,
            format_size(usage.used_bytes),
            format_size(usage.free_bytes),
            age_text(now, usage.measured_at)
        );
        if let Some(progress) = &usage.progress {
            let directory = progress.pending.last().map_or(".", String::as_str);
            println!(
                "  measuring {directory}; {} names examined",
                progress.visited
            );
        }
        if usage.entries.is_empty() && usage.progress.is_none() {
            println!("  no folders measured");
        }
        for entry in &usage.entries {
            let kind = match entry.kind {
                barge::UsageKind::BargeClass => "class total",
                barge::UsageKind::BargeArea => "barge area",
                barge::UsageKind::Unmanaged => "unmanaged",
            };
            println!(
                "  {}  {}  ({} files, {kind}, {}{})",
                entry.path,
                labelled_size(entry, now),
                entry.files,
                if entry.complete {
                    "measured "
                } else {
                    "sampled "
                },
                age_text(now, entry.measured_at)
            );
        }

        let mut candidates = usage
            .entries
            .iter()
            .filter(|entry| entry.cleanup_candidate_at(now))
            .peekable();
        if candidates.peek().is_some() {
            println!("  cleanup candidates by size (newest change over 7 days ago)");
            for entry in candidates {
                println!("    {}  {}", entry.path, labelled_size(entry, now));
            }
        }
    }
    Ok(())
}

fn cached<'a>(cache: &'a Option<UsageCache>, spec: &VolumeSpec) -> Option<&'a VolumeUsage> {
    cache.as_ref()?.volume(spec)
}

fn labelled_size(entry: &UsageEntry, now: u64) -> String {
    let mut size = format_size(entry.bytes);
    if !entry.complete {
        size.push_str(" (partial)");
    }
    if entry.stale_at(now) {
        size.push_str(" (stale)");
    }
    size
}

fn measurement_json(usage: &VolumeUsage, now: u64, limit: usize) -> Value {
    let entries: Vec<_> = usage
        .entries
        .iter()
        .take(limit)
        .map(|entry| {
            json!({
                "path": entry.path,
                "kind": entry.kind,
                "bytes": entry.bytes,
                "files": entry.files,
                "newest_mtime": entry.newest_mtime,
                "measured_at": entry.measured_at,
                "complete": entry.complete,
                "stale": entry.stale_at(now),
                "cleanup_candidate": entry.cleanup_candidate_at(now),
            })
        })
        .collect();
    json!({
        "used_bytes": usage.used_bytes,
        "free_bytes": usage.free_bytes,
        "measured_at": usage.measured_at,
        "entries": entries,
        "progress": usage.progress,
    })
}

pub(crate) fn status_json<'a>(
    cache: &Result<Option<UsageCache>>,
    volumes: impl Iterator<Item = &'a VolumeSpec>,
    now: u64,
) -> Value {
    match cache {
        Err(error) => json!({ "volumes": [], "error": error.to_string() }),
        Ok(cache) => {
            let volumes: Vec<_> = volumes.map(|spec| json!({
                "name": spec.name,
                "measurement": cached(cache, spec).map(|usage| measurement_json(usage, now, 3)),
            })).collect();
            json!({ "volumes": volumes, "error": null })
        }
    }
}

pub(crate) fn status_line(
    cache: &Result<Option<UsageCache>>,
    spec: &VolumeSpec,
    now: u64,
) -> String {
    let name = &spec.name;
    let Ok(cache) = cache else {
        return format!("{name} usage: unavailable");
    };
    let Some(usage) = cached(cache, spec) else {
        return format!("{name} usage: not measured yet");
    };
    let largest: Vec<_> = usage.entries.iter().take(3).collect();
    let age = largest
        .iter()
        .map(|entry| entry.measured_at)
        .min()
        .unwrap_or(usage.measured_at);
    let entries = if largest.is_empty() {
        if usage.progress.is_some() {
            "measuring folders"
        } else {
            "no folders measured"
        }
        .into()
    } else {
        largest
            .iter()
            .map(|entry| format!("{} {}", entry.path, labelled_size(entry, now)))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let observation = if largest.iter().any(|entry| entry.complete) {
        "measured"
    } else {
        "sampled"
    };
    format!(
        "{name} usage: {entries} ({observation} {})",
        age_text(now, age)
    )
}
