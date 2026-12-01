//! Host capacity owned by the caller, and the one wait that places a matching
//! run on a remote slot or on the host, whichever qualifies first.

use std::fmt;
use std::time::{Duration, Instant};

use super::machine_state::Unavailable;
use super::placement::{self, CandidateNote, CandidateStatus, RemoteStateProbe};
use super::targets::Targets;
use super::wait::{Queue, Waiter};
use super::{Resolution, RunRequest, Waiting};
use crate::os::HostLoad;
use crate::{Barge, Result};

const POLL: Duration = Duration::from_millis(20);
const HOST: &str = "host";

/// Build capacity that the caller owns, such as an operator's build permits.
///
/// `try_reserve` must not block. A `Some` reservation admits one run on the
/// host until it is dropped.
pub trait HostCapacity {
    /// Take one host reservation now, or return `None` when none is free.
    fn try_reserve(&self) -> Option<Box<dyn HostReservation>>;
}

/// One admitted host run. Dropping it releases the capacity.
pub trait HostReservation: Send {}

impl fmt::Debug for dyn HostReservation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("HostReservation")
    }
}

impl Barge {
    /// Place a `local_allowed` run whose host matches. Each poll checks remote
    /// slots first, so a free remote always wins a tie, and then asks
    /// `capacity` for a host reservation, which a critical host never gets. If
    /// neither qualifies, the poll repeats until `wait` expires. On expiry the
    /// host takes the run as the floor, without a reservation, so the caller's
    /// own queue admits it and the run is never stranded.
    pub(super) fn resolve_host_or_remote(
        &self,
        request: &RunRequest,
        targets: &mut Targets,
        wait: Option<Duration>,
        progress: &mut dyn FnMut(Waiting),
        probe: &dyn RemoteStateProbe,
        capacity: &dyn HostCapacity,
    ) -> Result<Resolution> {
        let started = Instant::now();
        let mut waiter = None;
        loop {
            let (remote, _) =
                self.resolve_remote(request, targets, Duration::ZERO, progress, probe, false)?;
            let mut candidates = remote.candidates;
            let unavailable = match remote.lease {
                Ok((lease, why)) => {
                    candidates.push(CandidateNote {
                        target: HOST.to_owned(),
                        status: CandidateStatus::Eligible,
                        note: placement::host_summary(&self.core.os.host_load()),
                    });
                    return Ok(Resolution::Remote {
                        lease,
                        why,
                        candidates,
                    });
                }
                Err(unavailable) => unavailable,
            };

            let host_load = self.core.os.host_load();
            if !host_load.is_critical() {
                if let Some(reservation) = capacity.try_reserve() {
                    return Ok(host_resolution(candidates, &host_load, Some(reservation)));
                }
            }

            let elapsed = started.elapsed();
            if wait.is_some_and(|limit| elapsed >= limit) {
                return Ok(host_resolution(candidates, &host_load, None));
            }

            match &unavailable {
                Unavailable::Full { machine } => Waiter::report(
                    &mut waiter,
                    self.state_dir(),
                    Queue::Machine,
                    machine,
                    progress,
                ),
                _ => Waiter::report(&mut waiter, self.state_dir(), Queue::Host, HOST, progress),
            }
            let pause = wait.map_or(POLL, |limit| POLL.min(limit.saturating_sub(elapsed)));
            std::thread::sleep(pause);
        }
    }
}

/// A host placement, with the host's note and `why` recorded in the candidates.
fn host_resolution(
    mut candidates: Vec<CandidateNote>,
    load: &HostLoad,
    reservation: Option<Box<dyn HostReservation>>,
) -> Resolution {
    candidates.push(CandidateNote {
        target: HOST.to_owned(),
        status: CandidateStatus::Selected,
        note: placement::host_summary(load),
    });
    let why = placement::explain_host(&candidates, load);
    Resolution::LocalNative {
        why,
        candidates,
        reservation,
    }
}
