//! Bookkeeping for the Mutter `IdleMonitor` watches the helper holds on its
//! session connection.
//!
//! Mutter's behaviour, from its `meta-idle-monitor.c`: a user-active watch
//! fires once and is removed. An idle watch is kept. It fires on each idle
//! period and is re-armed by the next input, so its id stays valid until it is
//! removed. The registry therefore holds at most one idle and one user-active
//! watch: it re-registers only when the idle threshold changes, removes the idle
//! watch it supersedes, and forgets a user-active watch once it has fired.

use super::PresenceEvent;
use crate::Result;

/// The Mutter calls the registry makes, behind a seam so tests can record them.
pub(crate) trait WatchBus {
    fn add_idle_watch(&self, threshold_ms: u64) -> Result<u32>;
    fn add_user_active_watch(&self) -> Result<u32>;
    /// Best effort: a watch that already fired or was dropped cannot be removed,
    /// and that is harmless.
    fn remove_watch(&self, id: u32);
}

#[derive(Debug, Default)]
pub(crate) struct WatchRegistry {
    idle: Option<(u32, u64)>,
    user_active: Option<u32>,
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
impl WatchRegistry {
    /// Hold one idle watch at `threshold_ms`. The same threshold is kept as it is.
    pub(crate) fn arm_idle(&mut self, bus: &dyn WatchBus, threshold_ms: u64) -> Result<()> {
        if let Some((_, armed)) = self.idle {
            if armed == threshold_ms {
                return Ok(());
            }
        }
        if let Some((superseded, _)) = self.idle.take() {
            bus.remove_watch(superseded);
        }
        let id = bus.add_idle_watch(threshold_ms)?;
        self.idle = Some((id, threshold_ms));
        Ok(())
    }

    /// Hold one user-active watch, which fires on the next input.
    pub(crate) fn arm_user_active(&mut self, bus: &dyn WatchBus) -> Result<()> {
        if self.user_active.is_some() {
            return Ok(());
        }
        self.user_active = Some(bus.add_user_active_watch()?);
        Ok(())
    }

    /// Discard tracked watch IDs without removing them on the bus (used when
    /// the compositor restarts and all previous watch IDs are invalid).
    pub(crate) fn clear(&mut self) {
        self.idle = None;
        self.user_active = None;
    }

    /// Translate a fired watch into its event. A user-active watch is spent once
    /// it fires. An idle watch stays registered: Mutter fires it again on the
    /// next idle period. An id the registry does not hold is ignored.
    pub(crate) fn fired(&mut self, id: u32) -> Option<PresenceEvent> {
        if self.idle.is_some_and(|(armed, _)| armed == id) {
            return Some(PresenceEvent::IdleThresholdReached);
        }
        if self.user_active == Some(id) {
            self.user_active = None;
            return Some(PresenceEvent::UserActive);
        }
        None
    }

    /// Remove every watch still held, when the helper exits.
    pub(crate) fn release(&mut self, bus: &dyn WatchBus) {
        if let Some((id, _)) = self.idle.take() {
            bus.remove_watch(id);
        }
        if let Some(id) = self.user_active.take() {
            bus.remove_watch(id);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::Error;

    #[derive(Default)]
    struct FakeBus {
        next_id: Mutex<u32>,
        calls: Mutex<Vec<String>>,
        refuse_adds: Mutex<bool>,
    }

    impl FakeBus {
        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }

        fn mint(&self) -> u32 {
            let mut next = self.next_id.lock().unwrap();
            *next += 1;
            *next
        }
    }

    impl WatchBus for FakeBus {
        fn add_idle_watch(&self, threshold_ms: u64) -> Result<u32> {
            if *self.refuse_adds.lock().unwrap() {
                return Err(Error::new("Mutter refused the watch"));
            }
            let id = self.mint();
            self.calls
                .lock()
                .unwrap()
                .push(format!("add_idle {threshold_ms} -> {id}"));
            Ok(id)
        }

        fn add_user_active_watch(&self) -> Result<u32> {
            if *self.refuse_adds.lock().unwrap() {
                return Err(Error::new("Mutter refused the watch"));
            }
            let id = self.mint();
            self.calls
                .lock()
                .unwrap()
                .push(format!("add_active -> {id}"));
            Ok(id)
        }

        fn remove_watch(&self, id: u32) {
            self.calls.lock().unwrap().push(format!("remove {id}"));
        }
    }

    #[test]
    fn an_idle_watch_at_the_same_threshold_is_registered_once() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_idle(&bus, 300_000).unwrap();
        assert_eq!(bus.calls(), ["add_idle 300000 -> 1"]);
    }

    #[test]
    fn a_new_threshold_removes_the_superseded_watch_before_adding_its_own() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_idle(&bus, 60_000).unwrap();
        assert_eq!(
            bus.calls(),
            ["add_idle 300000 -> 1", "remove 1", "add_idle 60000 -> 2"]
        );
        // The superseded watch is gone: its id cannot fire an event.
        assert_eq!(registry.fired(1), None);
        assert_eq!(registry.fired(2), Some(PresenceEvent::IdleThresholdReached));
    }

    #[test]
    fn a_fired_idle_watch_stays_registered_for_mutter_to_fire_again() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 60_000).unwrap();
        // Mutter fires an idle watch on each idle period, with no re-registration.
        assert_eq!(registry.fired(1), Some(PresenceEvent::IdleThresholdReached));
        assert_eq!(registry.fired(1), Some(PresenceEvent::IdleThresholdReached));
        registry.arm_idle(&bus, 60_000).unwrap();
        assert_eq!(bus.calls(), ["add_idle 60000 -> 1"]);
    }

    #[test]
    fn a_threshold_change_after_a_fired_idle_watch_removes_it() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 60_000).unwrap();
        assert_eq!(registry.fired(1), Some(PresenceEvent::IdleThresholdReached));
        registry.arm_idle(&bus, 300_000).unwrap();
        assert_eq!(
            bus.calls(),
            ["add_idle 60000 -> 1", "remove 1", "add_idle 300000 -> 2"]
        );
    }

    #[test]
    fn release_after_an_idle_watch_fired_still_removes_it() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 300_000).unwrap();
        assert_eq!(registry.fired(1), Some(PresenceEvent::IdleThresholdReached));
        registry.release(&bus);
        assert_eq!(bus.calls(), ["add_idle 300000 -> 1", "remove 1"]);
    }

    #[test]
    fn a_user_active_watch_is_registered_once_and_again_after_it_fires() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_user_active(&bus).unwrap();
        registry.arm_user_active(&bus).unwrap();
        assert_eq!(bus.calls(), ["add_active -> 1"]);
        assert_eq!(registry.fired(1), Some(PresenceEvent::UserActive));
        registry.arm_user_active(&bus).unwrap();
        assert_eq!(bus.calls(), ["add_active -> 1", "add_active -> 2"]);
    }

    #[test]
    fn an_unknown_watch_id_changes_nothing() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_user_active(&bus).unwrap();
        assert_eq!(registry.fired(9), None);
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_user_active(&bus).unwrap();
        assert_eq!(bus.calls(), ["add_idle 300000 -> 1", "add_active -> 2"]);
    }

    #[test]
    fn release_removes_each_held_watch_once() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_user_active(&bus).unwrap();
        registry.release(&bus);
        registry.release(&bus);
        assert_eq!(
            bus.calls(),
            [
                "add_idle 300000 -> 1",
                "add_active -> 2",
                "remove 1",
                "remove 2"
            ]
        );
    }

    #[test]
    fn a_refused_registration_holds_nothing_and_the_next_arm_succeeds() {
        let bus = FakeBus::default();
        *bus.refuse_adds.lock().unwrap() = true;
        let mut registry = WatchRegistry::default();
        assert!(registry.arm_idle(&bus, 300_000).is_err());
        assert!(registry.arm_user_active(&bus).is_err());
        *bus.refuse_adds.lock().unwrap() = false;
        registry.arm_idle(&bus, 300_000).unwrap();
        assert_eq!(bus.calls(), ["add_idle 300000 -> 1"]);
    }

    #[test]
    fn clear_drops_stale_watch_ids_so_rearming_registers_fresh_watches() {
        let bus = FakeBus::default();
        let mut registry = WatchRegistry::default();
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_user_active(&bus).unwrap();
        registry.clear();
        registry.arm_idle(&bus, 300_000).unwrap();
        registry.arm_user_active(&bus).unwrap();
        assert_eq!(
            bus.calls(),
            [
                "add_idle 300000 -> 1",
                "add_active -> 2",
                "add_idle 300000 -> 3",
                "add_active -> 4",
            ]
        );
    }
}
