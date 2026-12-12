//! Barge's CLI: argument parsing, the JSON envelope, exit codes and the human
//! summary. Every mechanic lives in the `barge` library.
//!
//! Exit codes: 0 success, 1 refused or not found, 2 usage error, 3 internal error. `--json` prints one document with
//! a top-level `schema` field, `barge.<kind>/<version>`.
//!
//! This file is dispatch only: each command is a module, and the document
//! envelope, the error document and the usage text are their own modules.

use std::process::ExitCode;

use barge::{Error, Result};

mod area;
mod args;
mod bind;
mod container;
mod doctor;
mod gateway;
mod human;
mod init;
mod layout;
mod machine;
mod maintain;
mod move_resource;
mod output;
mod prune;
mod root;
mod run;
mod scratch;
mod service;
mod service_gateway;
mod skill;
mod status;
mod storage_usage;
mod survey;
mod usage;
mod volume;

use crate::output::report_error;
use crate::usage::{canonical_arguments, help_for, known_command, usage_text};

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    // Everything after the first `--` is left untouched rather than parsed as
    // barge flags. Only the arguments before it can carry barge's own flags, at
    // any position in the command line.
    let separator = arguments.iter().position(|argument| argument == "--");
    let (before, after) = match separator {
        Some(index) => (arguments[..index].to_vec(), arguments[index..].to_vec()),
        None => (arguments, Vec::new()),
    };
    let mut cleaned: Vec<String> = Vec::with_capacity(before.len());
    let mut json = false;
    let mut help = false;
    for argument in &before {
        if argument == "--json" {
            json = true;
        } else if argument == "--help" || argument == "-h" {
            help = true;
        } else {
            cleaned.push(argument.clone());
        }
    }
    if help {
        print!("{}", help_for(&cleaned));
        return ExitCode::SUCCESS;
    }
    cleaned.extend(after);
    match run(&cleaned, json) {
        Ok(code) => code,
        Err(error) => {
            report_error(&error, json);
            ExitCode::from(match error.kind() {
                barge::ErrorKind::Refused | barge::ErrorKind::NotFound => 1,
                barge::ErrorKind::Usage => 2,
                _ => 3,
            })
        }
    }
}

/// Dispatch one command line. The first argument names the command; the rest
/// belong to it.
fn run(arguments: &[String], json: bool) -> Result<ExitCode> {
    match arguments {
        [] => return Err(Error::usage(usage_text())),
        [command, rest @ ..] if command == "help" => {
            print!("{}", help_for(rest));
            return Ok(ExitCode::SUCCESS);
        }
        [flag] if flag == "--version" => {
            let version = env!("CARGO_PKG_VERSION");
            let commit = env!("BARGE_BUILD_COMMIT");
            if json {
                output::document(
                    "barge.version/1",
                    vec![
                        ("version", serde_json::json!(version)),
                        ("commit", serde_json::json!(commit)),
                    ],
                )?;
            } else {
                println!("barge {version} ({commit})");
            }
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }

    // The launchd broker entry is internal and has never been public help.
    #[cfg(target_os = "macos")]
    if let [gateway, command, ..] = arguments {
        if gateway == "gateway" && command == barge_gateway::bind_broker::ENTRY {
            gateway::gateway(&arguments[1..], json)?;
            return Ok(ExitCode::SUCCESS);
        }
    }

    let canonical = canonical_arguments(arguments);
    let arguments = canonical.as_deref().unwrap_or(arguments);
    // Run accepts flags before its verb, so its parser checks the table
    // after reading those flags.
    if arguments[0] != "run" && !known_command(arguments) {
        return Err(Error::usage(help_for(arguments)));
    }
    dispatch(&arguments[0], &arguments[1..], json)
}

fn dispatch(command: &str, rest: &[String], json: bool) -> Result<ExitCode> {
    Ok(match command {
        "doctor" => doctor::doctor(rest, json)?,
        "init" => init::init(rest, json)?,
        "status" => {
            status::status(rest, json)?;
            ExitCode::SUCCESS
        }
        "usage" => {
            storage_usage::usage(rest, json)?;
            ExitCode::SUCCESS
        }
        "layout" => {
            layout::layout(rest, json)?;
            ExitCode::SUCCESS
        }
        "path" => {
            layout::resource_path(rest, json)?;
            ExitCode::SUCCESS
        }
        "env" if json => return Err(Error::usage("env does not support --json")),
        "env" => {
            layout::resource_env(rest)?;
            ExitCode::SUCCESS
        }
        "survey" => {
            survey::survey(rest, json)?;
            ExitCode::SUCCESS
        }
        "volume" => {
            volume::volume(rest, json)?;
            ExitCode::SUCCESS
        }
        "area" => {
            area::area(rest, json)?;
            ExitCode::SUCCESS
        }
        "root" => {
            root::root(rest, json)?;
            ExitCode::SUCCESS
        }
        "bind" => {
            bind::bind(rest, json)?;
            ExitCode::SUCCESS
        }
        "move" => {
            move_resource::move_resource(rest, json)?;
            ExitCode::SUCCESS
        }
        "prune" => {
            prune::prune(rest, json)?;
            ExitCode::SUCCESS
        }
        "scratch" => {
            scratch::scratch(rest, json)?;
            ExitCode::SUCCESS
        }
        "skill" => skill::skill(rest, json)?,
        "maintain" => {
            maintain::maintain(rest, json)?;
            ExitCode::SUCCESS
        }
        "machine" => {
            machine::machine(rest, json)?;
            ExitCode::SUCCESS
        }
        "gateway" => {
            gateway::gateway(rest, json)?;
            ExitCode::SUCCESS
        }
        "container" => {
            container::container(rest, json)?;
            ExitCode::SUCCESS
        }
        "service" => {
            service::run(rest, json)?;
            ExitCode::SUCCESS
        }
        "run" => {
            run::run(rest, json)?;
            ExitCode::SUCCESS
        }
        other => {
            return Err(Error::usage(format!(
                "unknown command {other:?}\n\n{}",
                usage_text()
            )))
        }
    })
}
