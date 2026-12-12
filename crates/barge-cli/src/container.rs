//! CLI inspection and explicit release for container reservations.

use barge::container::{ContainerClass, ContainerEndReason, ContainerOwner};
use barge::{Barge, Error, ErrorKind, Result};
use serde_json::json;

use crate::args::{expect_no_positionals, Options};
use crate::output::document;

pub(crate) fn container(arguments: &[String], json: bool) -> Result<()> {
    let Some((command, rest)) = arguments.split_first() else {
        return Err(Error::usage("container needs status or release"));
    };
    match command.as_str() {
        "status" => status(rest, json),
        "release" => release(rest, json),
        other => Err(Error::usage(format!("unknown container command {other:?}"))),
    }
}

fn status(arguments: &[String], json: bool) -> Result<()> {
    expect_no_positionals(&Options::parse(arguments, &[], &[])?)?;
    let leases = Barge::open_read_only()?.container_status()?;
    if json {
        return document("barge.container-status/1", vec![("leases", json!(leases))]);
    }
    if leases.is_empty() {
        println!("no container leases");
    }
    for lease in leases {
        let class = match lease.class {
            ContainerClass::Worker => "worker",
            ContainerClass::Interactive => "interactive",
        };
        let owner = match &lease.owner {
            ContainerOwner::Worktree(id) => format!("worktree {id}"),
            ContainerOwner::Checkout(path) => format!("checkout {}", path.display()),
        };
        let state = match lease.ended.map(|ending| ending.reason) {
            None => "active",
            Some(ContainerEndReason::OwnerEnded) => "owner ended",
            Some(ContainerEndReason::HoldReleased) => "hold released",
        };
        println!(
            "{} / {}: {} ({class}, {state}) owned by {owner}",
            lease.profile, lease.project, lease.id
        );
    }
    Ok(())
}

fn release(arguments: &[String], json: bool) -> Result<()> {
    let id = Options::parse(arguments, &[], &[])?.single("container release", "id")?;
    if let Err(error) = barge_containers::leases::release_container(&Barge::open()?, &id) {
        if error.kind() != ErrorKind::NotFound {
            return Err(error);
        }
    }
    if json {
        document("barge.container-return/1", vec![("id", json!(id))])
    } else {
        println!("released container lease {id}");
        Ok(())
    }
}
