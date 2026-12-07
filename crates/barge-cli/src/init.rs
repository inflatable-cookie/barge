use std::path::PathBuf;
use std::process::ExitCode;

use barge::{Barge, Error, ErrorKind, Result};
use serde_json::json;

use crate::args::{expect_no_positionals, Options};
use crate::human::{print_init, print_init_check};
use crate::output::document;

/// `barge init`: print the retirement notice, `--check` for leftover files/pointers,
/// or `--remove` a Barge-written `AGENTS.local.md`, exclude line, and `workflow` binding.
pub(crate) fn init(arguments: &[String], json: bool) -> Result<ExitCode> {
    let options = Options::parse(arguments, &["path", "project"], &["check", "remove"])?;
    expect_no_positionals(&options)?;
    let check = options.flag("check");
    let remove = options.flag("remove");
    if check && remove {
        return Err(Error::usage("--check and --remove cannot be used together"));
    }
    let repository = match options.get("path") {
        Some(path) => PathBuf::from(path),
        None => std::env::current_dir().map_err(|source| {
            Error::new(
                ErrorKind::Io,
                format!("cannot read the current directory: {source}"),
            )
        })?,
    };
    if check {
        let check = Barge::open_read_only()?.init_check(&repository)?;
        if json {
            document(
                "barge.init-check/1",
                vec![
                    ("path", json!(check.path)),
                    ("stale", json!(check.stale)),
                    ("local_file_present", json!(check.local_file_present)),
                    ("exclude_present", json!(check.exclude_present)),
                    ("binding_present", json!(check.binding_present)),
                    (
                        "committed_pointer_present",
                        json!(check.committed_pointer_present),
                    ),
                    ("warnings", json!(check.warnings)),
                ],
            )?;
        } else {
            print_init_check(&check);
        }
        return Ok(if check.is_clean() {
            ExitCode::SUCCESS
        } else {
            ExitCode::from(1)
        });
    }
    let report = if remove {
        Barge::open()?.init_remove(&repository)?
    } else {
        Barge::open_read_only()?.init(&repository)?
    };
    if json {
        document(
            "barge.init/1",
            vec![
                ("retired", json!(report.retired)),
                ("notice", json!(report.notice)),
                ("path", json!(report.path)),
                ("removed_file", json!(report.removed_file)),
                ("removed_exclude", json!(report.removed_exclude)),
                ("removed_binding", json!(report.removed_binding)),
                ("stale", json!(report.stale)),
                ("warnings", json!(report.warnings)),
            ],
        )?;
    } else {
        print_init(&report);
    }
    Ok(ExitCode::SUCCESS)
}
