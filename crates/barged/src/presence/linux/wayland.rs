//! Wayland seat idle notifications, including compositor-native inhibitors.

use std::collections::VecDeque;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};

use async_io::Async;
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::{wl_registry, wl_seat};
use wayland_client::{delegate_noop, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::idle_notify::v1::client::{
    ext_idle_notification_v1 as notification, ext_idle_notifier_v1 as notifier,
};

use super::super::{IdleSource, PresenceEvent};
use crate::{Error, Result};

pub(super) struct WaylandEvents {
    pub(super) idle: Arc<WaylandIdle>,
    socket: Async<OwnedFd>,
    queue: EventQueue<DispatchState>,
    state: DispatchState,
}

pub(super) struct WaylandIdle {
    connection: Connection,
    notifier: notifier::ExtIdleNotifierV1,
    seat: wl_seat::WlSeat,
    queue: QueueHandle<DispatchState>,
    watch: Mutex<Option<(u64, notification::ExtIdleNotificationV1)>>,
}

#[derive(Default)]
struct DispatchState {
    globals: Option<(u32, u32)>,
    removed: bool,
    events: VecDeque<(ObjectId, PresenceEvent)>,
}

impl WaylandEvents {
    pub(super) fn connect() -> Result<Option<Self>> {
        let connection = Connection::connect_to_env().map_err(wayland_error)?;
        let (globals, queue) =
            registry_queue_init::<DispatchState>(&connection).map_err(wayland_error)?;
        let selected = globals.contents().with_list(|list| {
            let notifier = list
                .iter()
                .find(|item| item.interface == notifier::ExtIdleNotifierV1::interface().name)?;
            let seat = list
                .iter()
                .find(|item| item.interface == wl_seat::WlSeat::interface().name)?;
            Some((notifier.name, seat.name))
        });
        let Some((notifier, seat)) = selected else {
            return Ok(None);
        };

        let handle = queue.handle();
        let socket = Async::new(
            connection
                .as_fd()
                .try_clone_to_owned()
                .map_err(wayland_error)?,
        )
        .map_err(wayland_error)?;
        let idle = Arc::new(WaylandIdle {
            connection,
            notifier: globals.registry().bind(notifier, 1, &handle, ()),
            seat: globals.registry().bind(seat, 1, &handle, ()),
            queue: handle,
            watch: Mutex::default(),
        });
        let state = DispatchState {
            globals: Some((notifier, seat)),
            ..DispatchState::default()
        };
        Ok(Some(Self {
            idle,
            socket,
            queue,
            state,
        }))
    }

    pub(super) async fn next_event(&mut self) -> Result<PresenceEvent> {
        loop {
            self.queue
                .dispatch_pending(&mut self.state)
                .map_err(wayland_error)?;
            if self.state.removed {
                return Err(Error::new("Wayland idle notifier or seat disappeared"));
            }
            while let Some((id, event)) = self.state.events.pop_front() {
                if self
                    .idle
                    .watch
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_ref()
                    .is_some_and(|(_, watch)| watch.id() == id)
                {
                    return Ok(event);
                }
            }
            if let Some(read) = self.queue.prepare_read() {
                // Read once before waiting, to cover bytes delivered between
                // dispatch_pending and registration with the I/O reactor.
                match read.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {
                        self.socket.readable().await.map_err(wayland_error)?;
                    }
                    Err(error) => return Err(wayland_error(error)),
                }
            }
        }
    }
}

impl IdleSource for WaylandIdle {
    fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()> {
        let mut watch = self
            .watch
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if watch
            .as_ref()
            .is_some_and(|(armed, _)| *armed == threshold_ms)
        {
            return Ok(());
        }
        if let Some((_, old)) = watch.take() {
            old.destroy();
        }
        let timeout = u32::try_from(threshold_ms).map_err(wayland_error)?;
        // Bind v1 and request the inhibitor-aware notification.
        let notification =
            self.notifier
                .get_idle_notification(timeout, &self.seat, &self.queue, ());
        self.connection.flush().map_err(wayland_error)?;
        *watch = Some((threshold_ms, notification));
        Ok(())
    }

    fn idle_time_ms(&self) -> Option<u64> {
        None
    }

    fn threshold_events_only(&self) -> bool {
        true
    }

    fn arm_user_active_watch(&self) -> Result<()> {
        // The same notification sends resumed after idled.
        Ok(())
    }
}

fn wayland_error(error: impl std::fmt::Display) -> Error {
    Error::new(format!("Wayland idle notification failed: {error}"))
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for DispatchState {
    fn event(
        state: &mut Self,
        _: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::GlobalRemove { name } = event {
            state.removed |= state
                .globals
                .is_some_and(|(notifier, seat)| name == notifier || name == seat);
        }
    }
}

delegate_noop!(DispatchState: ignore notifier::ExtIdleNotifierV1);
delegate_noop!(DispatchState: ignore wl_seat::WlSeat);

fn presence_event(event: notification::Event) -> Option<PresenceEvent> {
    match event {
        notification::Event::Idled => Some(PresenceEvent::IdleThresholdReached),
        notification::Event::Resumed => Some(PresenceEvent::UserActive),
        _ => None,
    }
}

impl Dispatch<notification::ExtIdleNotificationV1, ()> for DispatchState {
    fn event(
        state: &mut Self,
        proxy: &notification::ExtIdleNotificationV1,
        event: notification::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let Some(event) = presence_event(event) {
            state.events.push_back((proxy.id(), event));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wayland_notifications_supply_both_threshold_transitions() {
        assert_eq!(
            presence_event(notification::Event::Idled),
            Some(PresenceEvent::IdleThresholdReached)
        );
        assert_eq!(
            presence_event(notification::Event::Resumed),
            Some(PresenceEvent::UserActive)
        );
    }
}
