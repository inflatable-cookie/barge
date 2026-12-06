//! Start a service on an explicitly selected machine using the run source builder.

use super::{
    connect, machine_link, prepare_start, relay_context, resolve_remote_credentials, seal_start,
    validate_env_place_defaults, wake_configured, wake_timeout, PreparedStart, RemoteIdentity,
    RunEvent, SourceProgress, SyncTarget, Transport, UdpSender, STREAM_IDLE_TIMEOUT,
};
use crate::{
    validate_service_name, Error, ErrorKind, PowerState, Registry, Result, RunStartResponse,
    RunStreamEventKind, ServicePhase, ServicePort, ServiceStart, ServiceStatus,
    SystemGitCredentialFiller,
};
use barge::run::{validate_image_profile, RunOutcome, RunRequest, RunStage, RunVersion};
use std::time::Duration;

const START_TIMEOUT: Duration = Duration::from_secs(300);

/// Transfer a version 2 run request and launch its command on the named
/// machine. The returned service outlives this connection. A launch marked
/// running has assigned its ports and does not imply application readiness.
pub fn start_service(
    registry: &Registry,
    machine: &str,
    request: &RunRequest,
    ttl_s: Option<u64>,
    ports: Vec<ServicePort>,
    events: &mut dyn FnMut(RunEvent),
) -> Result<ServiceStatus> {
    start_service_named(registry, machine, request, ttl_s, ports, None, events)
}

/// Like [`start_service`], attaching a validated DNS-label service name.
pub fn start_service_named(
    registry: &Registry,
    machine: &str,
    request: &RunRequest,
    ttl_s: Option<u64>,
    ports: Vec<ServicePort>,
    name: Option<&str>,
    events: &mut dyn FnMut(RunEvent),
) -> Result<ServiceStatus> {
    if request.version != RunVersion::V2
        || request.command_offline
        || !request.outputs.is_empty()
        || request.outputs_max_bytes.is_some()
    {
        return Err(Error::usage(
            "services require a version 2 request with networking and no declared outputs",
        ));
    }
    let name = name.map(validate_service_name).transpose()?;
    if let Some(image) = &request.image {
        validate_image_profile(image).map_err(|error| Error::usage(error.to_string()))?;
    }
    validate_env_place_defaults(request)?;
    let (machine, link) = machine_link(registry, machine)?;
    let (secrets, relay_config) =
        resolve_remote_credentials(registry.state_dir(), machine.name(), request)?;
    let mut progress = SourceProgress::default();
    let connection = connect(
        machine.name(),
        || {
            link.run(|client| {
                let state = client.state_with_runs()?;
                if state.power == PowerState::Awake {
                    match state.max_services {
                        None => {
                            return Err(Error::refused("the daemon does not advertise services"))
                        }
                        Some(0) => {
                            return Err(Error::refused("services are disabled on this machine"))
                        }
                        Some(_) => {}
                    }
                }
                Ok((
                    state.power,
                    (client.clone(), RemoteIdentity::from_state(state)?),
                ))
            })
            .map(|reached| reached.value)
        },
        || wake_configured(&machine, &UdpSender).map(|_| ()),
        wake_timeout(&machine),
        &mut progress.waking_ms,
        events,
        None,
    )
    .map_err(|outcome| Error::refused(outcome_reason(&outcome)))?;
    let (client, identity) = connection.client;
    let PreparedStart {
        start,
        relay_policy,
        secrets,
    } = prepare_start(
        &client,
        SyncTarget {
            machine: machine.name(),
            slot: None,
        },
        request,
        &mut progress,
        connection.wake_window,
        &identity,
        secrets,
        relay_config.as_ref(),
        events,
        None,
    )
    .map_err(|error| error.error)?
    .ok_or_else(|| Error::refused("service start cancelled before upload"))?;

    let endpoints = RunStartResponse::new(&start.request_id);
    let mut service = ServiceStart::new(start, ttl_s, ports);
    if let Some(name) = name {
        service = service.with_name(name);
    }
    let request_digest = service.request_digest();
    seal_start(&mut service.run, &request_digest, &identity, secrets)?;
    let receipt = client.service_start(&service);
    let receipt = match receipt {
        Ok(receipt) => receipt,
        Err(error)
            if error.not_sent()
                || matches!(
                    error.kind(),
                    ErrorKind::Refused | ErrorKind::Usage | ErrorKind::NotFound
                ) =>
        {
            return Err(error)
        }
        Err(error) => client
            .service_status(&endpoints.request_id)
            .map_err(|_| unconfirmed(&endpoints.request_id, &error))?,
    };
    if receipt.id != endpoints.request_id {
        return Err(Error::new(
            ErrorKind::UnknownState,
            "daemon returned a mismatched service start receipt",
        ));
    }
    if receipt.phase != ServicePhase::Starting {
        return launched(receipt);
    }

    let filler = SystemGitCredentialFiller::default();
    let audit = |line: &str| eprintln!("{line}");
    let relay = relay_policy.as_ref().and_then(|policy| {
        relay_context(
            &endpoints.request_id,
            &request_digest,
            &identity,
            policy,
            &filler,
            &audit,
        )
    });
    let read = client.run_stream(
        &endpoints.stream_path,
        START_TIMEOUT,
        Some(STREAM_IDLE_TIMEOUT),
        &mut |event| {
            match event.event {
                RunStreamEventKind::Stage {
                    stage: RunStage::Running,
                }
                | RunStreamEventKind::Finished { .. } => return Ok(true),
                RunStreamEventKind::Stage {
                    stage: RunStage::Preparing,
                } => events(RunEvent::Stage(RunStage::Preparing)),
                RunStreamEventKind::GitCredentialRequest {
                    credential_id,
                    phase,
                    protocol,
                    host,
                    path,
                } => {
                    if let Some(relay) = &relay {
                        let answer =
                            relay.handle(credential_id, phase, &protocol, &host, path.as_deref());
                        client.git_credential(&endpoints.request_id, &answer)?;
                    }
                }
                _ => {}
            }
            Ok(false)
        },
    );
    // Recover a lost readiness event by inspecting the original ID.
    match client.service_status(&endpoints.request_id) {
        Ok(status) => launched(status),
        Err(error) => Err(unconfirmed(
            &endpoints.request_id,
            &read.err().unwrap_or(error),
        )),
    }
}

fn launched(status: ServiceStatus) -> Result<ServiceStatus> {
    match status.phase {
        ServicePhase::Running => Ok(status),
        ServicePhase::Finished => {
            let reason = status
                .outcome
                .as_ref()
                .map_or_else(|| "ended".to_owned(), outcome_reason);
            Err(Error::refused(format!(
                "service {} ended while starting: {reason}",
                status.id
            )))
        }
        _ => Err(Error::new(
            ErrorKind::UnknownState,
            format!(
                "service {} is {:?}; check its status",
                status.id, status.phase
            ),
        )),
    }
}

fn outcome_reason(outcome: &RunOutcome) -> String {
    match outcome {
        RunOutcome::Infrastructure { reason, .. } => reason.clone(),
        other => format!("{other:?}"),
    }
}

fn unconfirmed(id: &str, error: &Error) -> Error {
    Error::new(
        ErrorKind::UnknownState,
        format!("cannot confirm start of service {id}: {error}"),
    )
}
