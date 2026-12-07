use barge::{Barge, Class, Error, Result, DEFAULT_SCRATCH_TTL};
use serde_json::json;

use crate::args::{expect_no_positionals, Options};
use crate::human::{describe_size, print_sweep};
use crate::output::document;

pub(crate) fn scratch(arguments: &[String], json: bool) -> Result<()> {
    let Some(subcommand) = arguments.first().map(String::as_str) else {
        return Err(Error::usage("scratch needs new, done or sweep"));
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
            let project = options.required("project")?;
            let label = options.required("label")?;
            let ttl = options.duration("ttl")?.unwrap_or(DEFAULT_SCRATCH_TTL);
            let barge = Barge::open()?;
            let volume = match options.get("volume") {
                Some(volume) => volume,
                None => {
                    if options.get("fallback").is_some() {
                        return Err(Error::usage("--fallback requires --volume"));
                    }
                    let layout = barge.layout()?;
                    layout
                        .classes
                        .get(&Class::Scratch)
                        .ok_or_else(|| {
                            Error::not_found(
                                "class scratch has no layout; pass --volume or set one with `barge layout set scratch --volume V --path P`",
                            )
                        })?
                        .volume
                        .clone()
                }
            };
            let (scratch, root) = if let Some(fallback) = options.get("fallback") {
                barge.scratch_preferred(&[&volume, &fallback], &project, &label, ttl)?
            } else {
                let scratch = barge.scratch(&volume, &project)?;
                let root = scratch.create(&label, ttl)?;
                (scratch, root)
            };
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
        other => Err(Error::usage(format!(
            "unknown scratch command {other:?}; use new, done or sweep"
        ))),
    }
}
