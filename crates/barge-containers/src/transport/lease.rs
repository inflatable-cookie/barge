use barge::container::ContainerLease;

use crate::leases::{LeaseAcquireOutcome, LeaseError};

use super::ProcessTransport;

/// The reservation and hold this resource handle owns.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LeaseState {
    /// The resource needs no Barge reservation.
    Unmanaged,
    /// The resource has a reservation and this handle has a hold on it.
    Held,
    /// The reservation remains recorded and this handle has no hold.
    Reserved,
    /// The reservation was returned to its account.
    Returned,
}

/// Pair a transport with the reservation that keeps its resource available.
/// Finish using the transport before releasing its hold. Stop the stack
/// before returning the reservation. Dropping the resource releases any hold.
///
/// ```
/// use std::time::Duration;
/// use barge_containers::transport::{
///     LeaseState, LeasedResource, LocalTransport, ProcessTransport, TransportSpec,
/// };
///
/// let resource = LeasedResource::new(LocalTransport::new(), None);
/// assert_eq!(resource.lease_state(), LeaseState::Unmanaged);
/// let request = TransportSpec::new(
///     vec!["/bin/echo".into(), "ready".into()],
///     Duration::from_secs(5),
///     "probe resource",
/// );
/// assert_eq!(resource.transport().output(&request)?.stdout, b"ready\n");
/// # Ok::<(), barge_containers::Error>(())
/// ```
#[derive(Debug)]
#[non_exhaustive]
pub struct LeasedResource<T> {
    transport: T,
    reservation: Reservation,
}

#[derive(Debug)]
enum Reservation {
    Unmanaged,
    Managed(ContainerLease),
    Returned,
}

impl<T: ProcessTransport> LeasedResource<T> {
    /// Bind a transport to its resource's reservation, or use an unmanaged
    /// resource. Obtain managed reservations through `Barge::container_lease`.
    pub fn new(transport: T, lease: Option<ContainerLease>) -> Self {
        Self {
            transport,
            reservation: lease.map_or(Reservation::Unmanaged, Reservation::Managed),
        }
    }

    /// Bind a transport to the outcome of
    /// [`acquire_container_lease`](crate::leases::acquire_container_lease).
    pub fn from_acquisition(transport: T, outcome: LeaseAcquireOutcome) -> Self {
        let lease = match outcome {
            LeaseAcquireOutcome::Leased(lease) => Some(lease),
            LeaseAcquireOutcome::NotManaged => None,
        };
        Self::new(transport, lease)
    }

    /// Borrow the process and file transport.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Inspect the held or released reservation, if any.
    pub fn lease(&self) -> Option<&ContainerLease> {
        match &self.reservation {
            Reservation::Managed(lease) => Some(lease),
            Reservation::Unmanaged | Reservation::Returned => None,
        }
    }

    /// Inspect the resource's local hold and reservation state.
    pub fn lease_state(&self) -> LeaseState {
        match &self.reservation {
            Reservation::Unmanaged => LeaseState::Unmanaged,
            Reservation::Managed(lease) if lease.is_held() => LeaseState::Held,
            Reservation::Managed(_) => LeaseState::Reserved,
            Reservation::Returned => LeaseState::Returned,
        }
    }

    /// Release the hold while retaining the reservation.
    pub fn release(&mut self) -> Result<(), LeaseError> {
        if let Reservation::Managed(lease) = &mut self.reservation {
            lease.release()?;
        }
        Ok(())
    }

    /// Return the reservation after the stack has stopped. Safe to repeat.
    /// A failed return preserves the reservation and any hold for retry.
    pub fn return_lease(&mut self) -> Result<(), LeaseError> {
        if let Reservation::Managed(lease) = &mut self.reservation {
            lease.return_lease()?;
            self.reservation = Reservation::Returned;
        }
        Ok(())
    }
}
