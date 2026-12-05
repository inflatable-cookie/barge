//! XSync alarms on Xorg's IDLETIME system counter.

use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex};

use async_io::Async;
use x11rb::connection::Connection;
use x11rb::protocol::sync::{
    self, Alarm, AlarmNotifyEvent, Counter, CreateAlarmAux, Int64, ALARMSTATE, TESTTYPE, VALUETYPE,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::super::{IdleSource, PresenceEvent};
use crate::{Error, Result};

pub(super) struct X11Events {
    pub(super) idle: Arc<X11Idle>,
    socket: Async<OwnedFd>,
}

pub(super) struct X11Idle {
    connection: RustConnection,
    counter: Counter,
    active_alarm: Alarm,
    watches: Mutex<Alarms>,
}

#[derive(Default)]
struct Alarms {
    idle: Option<(Alarm, u64)>,
    watch_active: bool,
}

impl X11Events {
    pub(super) fn connect() -> Result<Option<Self>> {
        let (connection, _) = x11rb::connect(None).map_err(x11_error)?;
        sync::initialize(&connection, 3, 1)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        let counters = sync::list_system_counters(&connection)
            .map_err(x11_error)?
            .reply()
            .map_err(x11_error)?;
        let Some(counter) = counters
            .counters
            .into_iter()
            .find(|counter| counter.name == b"IDLETIME")
        else {
            return Ok(None);
        };
        let counter = counter.counter;
        let active_alarm = create_alarm(&connection, counter, 1, TESTTYPE::NEGATIVE_TRANSITION)?;
        let socket = Async::new_nonblocking(
            connection
                .stream()
                .as_fd()
                .try_clone_to_owned()
                .map_err(x11_error)?,
        )
        .map_err(x11_error)?;
        let idle = Arc::new(X11Idle {
            connection,
            counter,
            active_alarm,
            watches: Mutex::default(),
        });
        Ok(Some(Self { idle, socket }))
    }

    pub(super) async fn next_event(&self) -> Result<PresenceEvent> {
        loop {
            match self.idle.connection.poll_for_event().map_err(x11_error)? {
                Some(Event::SyncAlarmNotify(alarm)) => {
                    let mut watches = self
                        .idle
                        .watches
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(event) = watches.fired(self.idle.active_alarm, alarm)? {
                        return Ok(event);
                    }
                }
                Some(_) => {}
                None => self.socket.readable().await.map_err(x11_error)?,
            }
        }
    }
}

impl Alarms {
    fn fired(
        &mut self,
        active_alarm: Alarm,
        event: AlarmNotifyEvent,
    ) -> Result<Option<PresenceEvent>> {
        let is_idle = self.idle.is_some_and(|(id, _)| id == event.alarm);
        let is_active = active_alarm == event.alarm;
        // A zero delta makes a fired comparison alarm Inactive. Transition
        // alarms stay Active and can fire repeatedly at the same threshold.
        // https://xorg.freedesktop.org/archive/X11R7.7/doc/xextproto/sync.html
        if (is_idle || is_active) && event.state != ALARMSTATE::ACTIVE {
            return Err(Error::new("X11 XSync IDLETIME alarm became unavailable"));
        }
        if is_idle {
            return Ok(Some(PresenceEvent::IdleThresholdReached));
        }
        if is_active && std::mem::take(&mut self.watch_active) {
            return Ok(Some(PresenceEvent::UserActive));
        }
        Ok(None)
    }
}

impl IdleSource for X11Idle {
    fn arm_idle_watch(&self, threshold_ms: u64) -> Result<()> {
        let mut watches = self
            .watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if watches.idle.is_some_and(|(_, armed)| armed == threshold_ms) {
            return Ok(());
        }
        let threshold = u32::try_from(threshold_ms).map_err(x11_error)?;
        let new = create_alarm(
            &self.connection,
            self.counter,
            threshold,
            TESTTYPE::POSITIVE_TRANSITION,
        )?;
        if let Some((old, _)) = watches.idle.replace((new, threshold_ms)) {
            sync::destroy_alarm(&self.connection, old)
                .map_err(x11_error)?
                .check()
                .map_err(x11_error)?;
        }
        Ok(())
    }

    fn idle_time_ms(&self) -> Option<u64> {
        let value = sync::query_counter(&self.connection, self.counter)
            .ok()?
            .reply()
            .ok()?
            .counter_value;
        let hi = u32::try_from(value.hi).ok()?;
        Some((u64::from(hi) << 32) | u64::from(value.lo))
    }

    fn arm_user_active_watch(&self) -> Result<()> {
        // Keep the server-side alarm registered so input between sampling the
        // counter and arming the activity watch cannot be missed.
        self.watches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .watch_active = true;
        Ok(())
    }
}

fn create_alarm(
    connection: &RustConnection,
    counter: Counter,
    threshold: u32,
    test: TESTTYPE,
) -> Result<Alarm> {
    let id = connection.generate_id().map_err(x11_error)?;
    let values = CreateAlarmAux::new()
        .counter(counter)
        .value_type(VALUETYPE::ABSOLUTE)
        .value(Int64 {
            hi: 0,
            lo: threshold,
        })
        .test_type(test)
        // A transition alarm with zero delta repeats at the same threshold.
        .delta(Int64 { hi: 0, lo: 0 })
        .events(1_u32);
    sync::create_alarm(connection, id, &values)
        .map_err(x11_error)?
        .check()
        .map_err(x11_error)?;
    Ok(id)
}

fn x11_error(error: impl std::fmt::Display) -> Error {
    Error::new(format!("X11 XSync IDLETIME failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notify(alarm: Alarm, state: ALARMSTATE) -> AlarmNotifyEvent {
        AlarmNotifyEvent {
            response_type: 0,
            kind: 0,
            sequence: 0,
            alarm,
            timestamp: 0,
            counter_value: Int64 { hi: 0, lo: 0 },
            alarm_value: Int64 { hi: 0, lo: 0 },
            state,
        }
    }

    #[test]
    fn x11_alarms_route_only_live_idle_and_armed_activity_events() {
        let mut watches = Alarms {
            idle: Some((1, 300_000)),
            watch_active: false,
        };
        let active = 2;
        assert_eq!(
            watches
                .fired(active, notify(3, ALARMSTATE::DESTROYED))
                .unwrap(),
            None
        );
        assert_eq!(
            watches
                .fired(active, notify(active, ALARMSTATE::ACTIVE))
                .unwrap(),
            None
        );
        assert_eq!(
            watches
                .fired(active, notify(1, ALARMSTATE::ACTIVE))
                .unwrap(),
            Some(PresenceEvent::IdleThresholdReached)
        );
        watches.watch_active = true;
        assert_eq!(
            watches
                .fired(active, notify(active, ALARMSTATE::ACTIVE))
                .unwrap(),
            Some(PresenceEvent::UserActive)
        );
        assert_eq!(
            watches
                .fired(active, notify(active, ALARMSTATE::ACTIVE))
                .unwrap(),
            None
        );
        assert_eq!(
            watches
                .fired(active, notify(1, ALARMSTATE::ACTIVE))
                .unwrap(),
            Some(PresenceEvent::IdleThresholdReached)
        );
        assert!(watches
            .fired(active, notify(1, ALARMSTATE::INACTIVE))
            .is_err());
        assert!(watches
            .fired(active, notify(active, ALARMSTATE::DESTROYED))
            .is_err());
    }
}
