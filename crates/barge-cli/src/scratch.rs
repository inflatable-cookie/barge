use barge::{Barge, Error, Result, ScratchDefaults, DEFAULT_SCRATCH_TTL};
use serde_json::json;

use crate::args::{expect_no_positionals, positive_duration, Options};
use crate::human::{describe_size, duration_text, print_sweep};
use crate::output::{document, documented_scratch_defaults};

pub(crate) fn scratch(arguments: &[String], json: bool) -> Result<()> {
    let Some(subcommand) = arguments.first().map(String::as_str) else {
        return Err(Error::usage("scratch needs new, done, sweep or defaults"));
    };
    let rest = &arguments[1..];
    match subcommand {
        "new" => {
            let options = Options::parse(
                rest,
                &["volume", "fallback", "project", "label", "ttl"],
                &[],
            )?;
            expect_no_positionals(&options)?;
            let label = options.required("label")?;
            let ttl = options.duration("ttl")?;
            let volume = options.get("volume");
            let fallback = options.get("fallback");
            let project = options.get("project");
            let barge = Barge::open()?;
            let (scratch, root) = barge.scratch_new(
                volume.as_deref(),
                fallback.as_deref(),
                project.as_deref(),
                &label,
                ttl,
                None,
            )?;
            if json {
                document(
                    "barge.scratch/1",
                    vec![
                        ("area_key", json!(scratch.area().key().label())),
                        ("volume_name", json!(scratch.area().volume().name())),
                        ("root", json!(root)),
                    ],
                )?;
            } else {
                println!("{}", root.path.display());
            }
            Ok(())
        }
        "done" => {
            let options = Options::parse(rest, &["volume", "project"], &[])?;
            let target = options.single("scratch done", "path|id")?;
            let barge = Barge::open()?;
            let eviction = barge.scratch_done(
                &target,
                options.get("volume").as_deref(),
                options.get("project").as_deref(),
            )?;
            if json {
                document(
                    "barge.root-evicted/1",
                    vec![("action", json!("evicted")), ("eviction", json!(eviction))],
                )?;
            } else {
                println!(
                    "evicted {} from {} ({}), trash at {}",
                    eviction.id,
                    eviction.area,
                    describe_size(eviction.bytes, eviction.bytes_approximate),
                    eviction.trash_path.display()
                );
                if let Some(reason) = &eviction.kept_reason {
                    println!("trash kept at {}: {reason}", eviction.trash_path.display());
                }
            }
            Ok(())
        }
        "sweep" => {
            let options = Options::parse(rest, &["volume", "project"], &[])?;
            expect_no_positionals(&options)?;
            let volume = options.required("volume")?;
            let barge = Barge::open()?;
            let report = barge.sweep_scratch(&volume, options.get("project").as_deref())?;
            if json {
                document("barge.sweep/1", vec![("sweep", json!(report))])?;
            } else {
                print_sweep(&report);
            }
            Ok(())
        }
        "defaults" => scratch_defaults(rest, json),
        other => Err(Error::usage(format!(
            "unknown scratch command {other:?}; use new, done, sweep or defaults"
        ))),
    }
}

fn scratch_defaults(arguments: &[String], json: bool) -> Result<()> {
    let options = Options::parse(
        arguments,
        &["volume", "fallback", "ttl"],
        &["clear-volume", "clear-fallback", "clear-ttl"],
    )?;
    expect_no_positionals(&options)?;

    let set_volume = options.get("volume");
    let set_fallback = options.get("fallback");
    let set_ttl = options.get("ttl");
    let clear_volume = options.flag("clear-volume");
    let clear_fallback = options.flag("clear-fallback");
    let clear_ttl = options.flag("clear-ttl");

    if set_volume.is_some() && clear_volume {
        return Err(Error::usage(
            "--volume and --clear-volume cannot be used together",
        ));
    }
    if set_fallback.is_some() && clear_fallback {
        return Err(Error::usage(
            "--fallback and --clear-fallback cannot be used together",
        ));
    }
    if set_ttl.is_some() && clear_ttl {
        return Err(Error::usage(
            "--ttl and --clear-ttl cannot be used together",
        ));
    }

    let mutating = set_volume.is_some()
        || set_fallback.is_some()
        || set_ttl.is_some()
        || clear_volume
        || clear_fallback
        || clear_ttl;

    let saved = if !mutating {
        Barge::open_read_only()?.scratch_defaults()?
    } else {
        let parsed_ttl = set_ttl
            .as_deref()
            .map(|text| positive_duration("ttl", text))
            .transpose()?;
        let barge = Barge::open()?;
        let mut next = barge
            .scratch_defaults()?
            .unwrap_or_else(ScratchDefaults::new);
        if clear_volume {
            next.volume = None;
            next.fallback = None;
        }
        if let Some(volume) = set_volume {
            next.volume = Some(volume);
        }
        if clear_fallback {
            next.fallback = None;
        }
        if let Some(fallback) = set_fallback {
            next.fallback = Some(fallback);
        }
        if clear_ttl {
            next.ttl_s = None;
        }
        if let Some(ttl) = parsed_ttl {
            next.ttl_s = Some(ttl.as_secs());
        }
        Some(barge.set_scratch_defaults(next)?)
    };

    if json {
        document(
            "barge.scratch-defaults/1",
            vec![("defaults", documented_scratch_defaults(saved))],
        )?;
    } else {
        println!("{}", format_defaults_line(saved.as_ref()));
    }
    Ok(())
}

pub(crate) fn format_defaults_line(defaults: Option<&ScratchDefaults>) -> String {
    let ttl_s = defaults
        .and_then(|d| d.ttl_s)
        .unwrap_or(DEFAULT_SCRATCH_TTL.as_secs());
    let ttl = duration_text(ttl_s);
    match defaults.and_then(|d| d.volume.as_deref()) {
        Some(volume) => match defaults.and_then(|d| d.fallback.as_deref()) {
            Some(fallback) => {
                format!("scratch defaults: volume {volume}, fallback {fallback}, ttl {ttl}")
            }
            None => format!("scratch defaults: volume {volume}, ttl {ttl}"),
        },
        None => format!("scratch defaults: not set (ttl {ttl}; set with barge scratch defaults)"),
    }
}
