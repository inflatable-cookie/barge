use std::ffi::{c_char, c_void, CStr};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use super::{
    IdleSource, InhibitorSource, MonotonicSystemClock, PresenceClock, PresenceEvent,
    PresenceMonitor, SessionState,
};
use crate::{Error, Result};

/// Bounded re-check interval while the unlocked macOS session is idle or
/// display-inhibited (allowed by the macOS platform exception; while active
/// without an inhibitor, waits adaptively until the 5m threshold).
const MACOS_IDLE_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const CF_NUMBER_SINT64_TYPE: isize = 4;
const CF_NOTIFICATION_DELIVER_IMMEDIATELY: isize = 4;
const CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE: u32 = 0;
const CG_ANY_INPUT_EVENT_TYPE: u32 = u32::MAX;
const IO_MESSAGE_CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
const IO_MESSAGE_SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
const IO_MESSAGE_SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;
const IO_RETURN_SUCCESS: i32 = 0;

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
    fn CGEventSourceSecondsSinceLastEventType(state_id: u32, event_type: u32) -> f64;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    fn CFStringCreateWithCString(
        allocator: *const c_void,
        text: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFGetTypeID(value: *const c_void) -> usize;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(value: *const c_void) -> u8;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value_ptr: *mut c_void) -> u8;
    fn CFRetain(cf: *const c_void) -> *const c_void;
    fn CFRelease(value: *const c_void);
    fn CFNotificationCenterGetDistributedCenter() -> *const c_void;
    fn CFNotificationCenterGetDarwinNotifyCenter() -> *const c_void;
    fn CFNotificationCenterAddObserver(
        center: *const c_void,
        observer: *const c_void,
        callback: extern "C" fn(
            *const c_void,
            *mut c_void,
            *const c_void,
            *const c_void,
            *const c_void,
        ),
        name: *const c_void,
        object: *const c_void,
        suspension_behavior: isize,
    );
    fn CFNotificationCenterRemoveEveryObserver(center: *const c_void, observer: *const c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopRunInMode(
        mode: *const c_void,
        seconds: f64,
        return_after_source_handled: u8,
    ) -> i32;
    fn CFRunLoopStop(rl: *mut c_void);
    fn CFRunLoopAddSource(rl: *mut c_void, source: *const c_void, mode: *const c_void);
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMCopyAssertionsStatus(assertions_status: *mut *const c_void) -> i32;
    fn IORegisterForSystemPower(
        refcon: *mut c_void,
        port_ref: *mut *mut c_void,
        callback: extern "C" fn(*mut c_void, u32, u32, *mut c_void),
        notifier: *mut u32,
    ) -> u32;
    fn IONotificationPortGetRunLoopSource(notify: *mut c_void) -> *const c_void;
    fn IONotificationPortDestroy(notify: *mut c_void);
    fn IODeregisterForSystemPower(notifier: *mut u32) -> i32;
    fn IOAllowPowerChange(kernel_port: u32, notification_id: isize) -> i32;
    fn IOServiceClose(connect: u32) -> i32;
}

struct SendRunLoop(*mut c_void);
// SAFETY: `CFRunLoopRef` is retained across threads only to invoke the
// documented thread-safe `CFRunLoopStop` and `CFRelease` on teardown.
unsafe impl Send for SendRunLoop {}

#[derive(Default)]
struct RunLoopSlot {
    run_loop: Mutex<Option<SendRunLoop>>,
    ready: Condvar,
}

struct CallbackContext {
    tx: mpsc::Sender<PresenceEvent>,
    clock: Arc<MonotonicSystemClock>,
    power_port: Mutex<u32>,
}

struct MacosPresenceSource;

impl IdleSource for MacosPresenceSource {
    fn arm_idle_watch(&self, _threshold_ms: u64) -> Result<()> {
        self.idle_time_ms()
            .map(|_| ())
            .ok_or_else(|| Error::new("CoreGraphics idle counter is unavailable"))
    }

    fn idle_time_ms(&self) -> Option<u64> {
        // SAFETY: CoreGraphics thread-safe query taking scalar integer arguments.
        let seconds = unsafe {
            CGEventSourceSecondsSinceLastEventType(
                CG_EVENT_SOURCE_STATE_COMBINED_SESSION_STATE,
                CG_ANY_INPUT_EVENT_TYPE,
            )
        };
        (seconds.is_finite() && seconds >= 0.0).then(|| (seconds * 1000.0).round() as u64)
    }

    fn arm_user_active_watch(&self) -> Result<()> {
        Ok(())
    }
}

impl InhibitorSource for MacosPresenceSource {
    fn is_idle_inhibited(&self) -> bool {
        let mut status_dict: *const c_void = std::ptr::null();
        // SAFETY: `status_dict` is a valid out-pointer; when `IO_RETURN_SUCCESS`,
        // CoreFoundation owns the returned dictionary and we release it below.
        let rc = unsafe { IOPMCopyAssertionsStatus(&raw mut status_dict) };
        if rc != IO_RETURN_SUCCESS || status_dict.is_null() {
            return false;
        }
        let inhibited = dict_positive_i64(status_dict, c"PreventUserIdleDisplaySleep")
            || dict_positive_i64(status_dict, c"NoDisplaySleepAssertion");
        // SAFETY: `status_dict` was returned non-null by `IOPMCopyAssertionsStatus`.
        unsafe { CFRelease(status_dict) };
        inhibited
    }
}

fn dict_positive_i64(dict: *const c_void, key: &CStr) -> bool {
    // SAFETY: `key` is a valid NUL-terminated static C string, and `dict` is
    // a valid retained CFDictionary for the duration of this call.
    unsafe {
        let cf_key =
            CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), CF_STRING_ENCODING_UTF8);
        if cf_key.is_null() {
            return false;
        }
        let value = CFDictionaryGetValue(dict, cf_key);
        let active = if value.is_null() || CFGetTypeID(value) != CFNumberGetTypeID() {
            false
        } else {
            let mut count: i64 = 0;
            CFNumberGetValue(
                value,
                CF_NUMBER_SINT64_TYPE,
                (&raw mut count).cast::<c_void>(),
            ) != 0
                && count > 0
        };
        CFRelease(cf_key);
        active
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DictBool {
    Absent,
    Value(bool),
    Malformed,
}

fn dict_bool(dict: *const c_void, key: &CStr) -> DictBool {
    // SAFETY: `key` is a valid NUL-terminated static C string, and `dict` is
    // a valid retained CFDictionary for the duration of this call.
    unsafe {
        let cf_key =
            CFStringCreateWithCString(std::ptr::null(), key.as_ptr(), CF_STRING_ENCODING_UTF8);
        if cf_key.is_null() {
            return DictBool::Malformed;
        }
        let value = CFDictionaryGetValue(dict, cf_key);
        let result = if value.is_null() {
            DictBool::Absent
        } else if CFGetTypeID(value) == CFBooleanGetTypeID() {
            DictBool::Value(CFBooleanGetValue(value) != 0)
        } else {
            DictBool::Malformed
        };
        CFRelease(cf_key);
        result
    }
}

/// Classify a macOS WindowServer session dictionary.
///
/// Apple defines `kCGSessionOnConsoleKey` as `"kCGSSessionOnConsoleKey"`.
/// Missing or malformed console-ownership evidence returns `Unknown`; an
/// explicit `false` reports `Inactive` (fast-user-switched off-console);
/// WindowServer omits `CGSSessionScreenIsLocked` when unlocked, whereas a
/// malformed lock value fails closed to `Unknown`.
fn classify_macos_session(on_console: DictBool, screen_locked: DictBool) -> SessionState {
    match on_console {
        DictBool::Value(false) => SessionState::Inactive,
        DictBool::Absent | DictBool::Malformed => SessionState::Unknown,
        DictBool::Value(true) => match screen_locked {
            DictBool::Value(true) => SessionState::Locked,
            DictBool::Value(false) | DictBool::Absent => SessionState::ActiveGraphical,
            DictBool::Malformed => SessionState::Unknown,
        },
    }
}

fn query_macos_session() -> SessionState {
    // SAFETY: `CGSessionCopyCurrentDictionary` takes no inputs and returns
    // either null or a retained CFDictionary that we release below.
    unsafe {
        let dict = CGSessionCopyCurrentDictionary();
        if dict.is_null() {
            return SessionState::Unknown;
        }
        let on_console = dict_bool(dict, c"kCGSSessionOnConsoleKey");
        let screen_locked = dict_bool(dict, c"CGSSessionScreenIsLocked");
        CFRelease(dict);
        classify_macos_session(on_console, screen_locked)
    }
}

extern "C" fn session_notification_cb(
    _center: *const c_void,
    observer: *mut c_void,
    _name: *const c_void,
    _object: *const c_void,
    _user_info: *const c_void,
) {
    if observer.is_null() {
        return;
    }
    // SAFETY: `observer` points to an `Arc<CallbackContext>` leaked for the
    // lifetime of the runloop thread and reclaimed only after observers are removed.
    let ctx = unsafe { &*(observer.cast::<CallbackContext>()) };
    let _ = ctx
        .tx
        .send(PresenceEvent::SessionChanged(query_macos_session()));
}

extern "C" fn darwin_notification_cb(
    _center: *const c_void,
    observer: *mut c_void,
    _name: *const c_void,
    _object: *const c_void,
    _user_info: *const c_void,
) {
    if observer.is_null() {
        return;
    }
    // SAFETY: `observer` points to the live `CallbackContext` for the runloop thread.
    let ctx = unsafe { &*(observer.cast::<CallbackContext>()) };
    let _ = ctx.tx.send(PresenceEvent::Refresh);
}

extern "C" fn power_notification_cb(
    refcon: *mut c_void,
    _service: u32,
    message_type: u32,
    message_argument: *mut c_void,
) {
    if refcon.is_null() {
        return;
    }
    // SAFETY: `refcon` points to the live `CallbackContext` for the runloop thread.
    let ctx = unsafe { &*(refcon.cast::<CallbackContext>()) };
    match message_type {
        IO_MESSAGE_CAN_SYSTEM_SLEEP => {
            let port = *ctx
                .power_port
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if port != 0 {
                // SAFETY: `port` is the live root domain connection and `message_argument`
                // carries the notification ID passed by IOKit.
                unsafe { IOAllowPowerChange(port, message_argument as isize) };
            }
        }
        IO_MESSAGE_SYSTEM_WILL_SLEEP => {
            let port = *ctx
                .power_port
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if port != 0 {
                // SAFETY: `port` is the live root domain connection and `message_argument`
                // carries the notification ID passed by IOKit.
                unsafe { IOAllowPowerChange(port, message_argument as isize) };
            }
            let _ = ctx.tx.send(PresenceEvent::PrepareForSleep {
                starting: true,
                monotonic: ctx.clock.monotonic(),
            });
        }
        IO_MESSAGE_SYSTEM_HAS_POWERED_ON => {
            let _ = ctx.tx.send(PresenceEvent::PrepareForSleep {
                starting: false,
                monotonic: ctx.clock.monotonic(),
            });
        }
        _ => {}
    }
}

pub(super) fn run(output: &Path, stop_rx: mpsc::Receiver<()>) -> Result<()> {
    let clock = Arc::new(MonotonicSystemClock::default());
    let source = Arc::new(MacosPresenceSource);
    let (tx, rx) = mpsc::channel::<PresenceEvent>();
    let stopping = Arc::new(AtomicBool::new(false));
    let slot = Arc::new(RunLoopSlot::default());

    let stop_tx = tx.clone();
    let stop_flag = Arc::clone(&stopping);
    let stop_slot = Arc::clone(&slot);
    thread::Builder::new()
        .name("barged-presence-stop".to_string())
        .spawn(move || {
            let _ = stop_rx.recv();
            stop_flag.store(true, Ordering::SeqCst);
            {
                let guard = stop_slot
                    .run_loop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(rl) = guard.as_ref().map(|s| s.0) {
                    // SAFETY: holding `stop_slot.run_loop` guarantees `run()`
                    // cannot take and `CFRelease` the run loop before
                    // `CFRunLoopStop` returns.
                    unsafe { CFRunLoopStop(rl) };
                }
            }
            let _ = stop_tx.send(PresenceEvent::Stop);
        })
        .map_err(|e| Error::new(format!("cannot start presence stop watcher: {e}")))?;

    let ctx = Arc::new(CallbackContext {
        tx,
        clock: Arc::clone(&clock),
        power_port: Mutex::new(0),
    });
    let runloop_thread = spawn_macos_watcher(ctx, Arc::clone(&slot), Arc::clone(&stopping))?;

    let clock_dyn: Arc<dyn PresenceClock> = clock;
    let mut monitor = PresenceMonitor::new(output, Some(source.clone()), source, clock_dyn)
        .with_refresh_interval(Some(MACOS_IDLE_CHECK_INTERVAL));
    let outcome = monitor
        .init(query_macos_session())
        .and_then(|()| monitor.run_loop(&rx));

    stopping.store(true, Ordering::SeqCst);
    let rl_to_release = {
        let mut guard = slot
            .run_loop
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.take().map(|s| s.0)
    };
    if let Some(rl) = rl_to_release {
        // SAFETY: `rl` was retained for this cleanup path and `CFRunLoopStop`
        // is thread-safe.
        unsafe {
            CFRunLoopStop(rl);
            CFRelease(rl.cast::<c_void>());
        }
    }
    let _ = runloop_thread.join();
    outcome
}

fn spawn_macos_watcher(
    ctx: Arc<CallbackContext>,
    slot: Arc<RunLoopSlot>,
    stopping: Arc<AtomicBool>,
) -> Result<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("barged-presence-macos".to_string())
        .spawn(move || {
            let raw_ctx = Arc::into_raw(Arc::clone(&ctx)).cast::<c_void>().cast_mut();
            // SAFETY: CoreFoundation runloop, distributed/Darwin notification centers,
            // and IOKit power registration are initialized and torn down on this thread;
            // `raw_ctx` stays valid until all observers and power ports are deregistered.
            unsafe {
                let rl = CFRunLoopGetCurrent();
                CFRetain(rl.cast::<c_void>());
                {
                    let mut guard = slot
                        .run_loop
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    *guard = Some(SendRunLoop(rl));
                    slot.ready.notify_all();
                }

                let dist = CFNotificationCenterGetDistributedCenter();
                for name in [
                    c"com.apple.screenIsLocked",
                    c"com.apple.screenIsUnlocked",
                    c"com.apple.screensaver.didstart",
                    c"com.apple.screensaver.didstop",
                    c"com.apple.sessionDidResignActive",
                    c"com.apple.sessionDidBecomeActive",
                ] {
                    let cf_name = CFStringCreateWithCString(
                        std::ptr::null(),
                        name.as_ptr(),
                        CF_STRING_ENCODING_UTF8,
                    );
                    if !cf_name.is_null() {
                        CFNotificationCenterAddObserver(
                            dist,
                            raw_ctx,
                            session_notification_cb,
                            cf_name,
                            std::ptr::null(),
                            CF_NOTIFICATION_DELIVER_IMMEDIATELY,
                        );
                        CFRelease(cf_name);
                    }
                }

                let darwin = CFNotificationCenterGetDarwinNotifyCenter();
                for name in [
                    c"com.apple.coregraphics.GUIConsoleSessionChanged",
                    c"com.apple.coregraphics.GUISessionUserChanged",
                ] {
                    let cf_name = CFStringCreateWithCString(
                        std::ptr::null(),
                        name.as_ptr(),
                        CF_STRING_ENCODING_UTF8,
                    );
                    if !cf_name.is_null() {
                        CFNotificationCenterAddObserver(
                            darwin,
                            raw_ctx,
                            session_notification_cb,
                            cf_name,
                            std::ptr::null(),
                            0,
                        );
                        CFRelease(cf_name);
                    }
                }
                let advisory_name = CFStringCreateWithCString(
                    std::ptr::null(),
                    c"com.apple.system.powermanagement.SystemLoadAdvisory".as_ptr(),
                    CF_STRING_ENCODING_UTF8,
                );
                if !advisory_name.is_null() {
                    CFNotificationCenterAddObserver(
                        darwin,
                        raw_ctx,
                        darwin_notification_cb,
                        advisory_name,
                        std::ptr::null(),
                        0,
                    );
                    CFRelease(advisory_name);
                }

                let mut notify_port: *mut c_void = std::ptr::null_mut();
                let mut notifier: u32 = 0;
                let root_port = IORegisterForSystemPower(
                    raw_ctx,
                    &raw mut notify_port,
                    power_notification_cb,
                    &raw mut notifier,
                );
                if root_port != 0 && !notify_port.is_null() {
                    *ctx.power_port
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = root_port;
                    let power_source = IONotificationPortGetRunLoopSource(notify_port);
                    if !power_source.is_null() {
                        CFRunLoopAddSource(rl, power_source, kCFRunLoopDefaultMode);
                    }
                }

                while !stopping.load(Ordering::SeqCst) {
                    CFRunLoopRunInMode(kCFRunLoopDefaultMode, 3600.0, 0);
                }

                CFNotificationCenterRemoveEveryObserver(dist, raw_ctx);
                CFNotificationCenterRemoveEveryObserver(darwin, raw_ctx);
                if root_port != 0 {
                    *ctx.power_port
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = 0;
                    IODeregisterForSystemPower(&raw mut notifier);
                    if !notify_port.is_null() {
                        IONotificationPortDestroy(notify_port);
                    }
                    IOServiceClose(root_port);
                }
                drop(Arc::from_raw(raw_ctx.cast::<CallbackContext>()));
            }
        })
        .map_err(|e| Error::new(format!("cannot start macOS presence watcher: {e}")))
}

#[cfg(test)]
mod tests {
    use super::{classify_macos_session, DictBool};
    use crate::presence::SessionState;

    #[test]
    fn macos_session_classifies_console_ownership_locks_and_missing_evidence() {
        assert_eq!(
            classify_macos_session(DictBool::Value(true), DictBool::Absent),
            SessionState::ActiveGraphical
        );
        assert_eq!(
            classify_macos_session(DictBool::Value(true), DictBool::Value(false)),
            SessionState::ActiveGraphical
        );
        assert_eq!(
            classify_macos_session(DictBool::Value(true), DictBool::Value(true)),
            SessionState::Locked
        );
        assert_eq!(
            classify_macos_session(DictBool::Value(false), DictBool::Absent),
            SessionState::Inactive
        );
        assert_eq!(
            classify_macos_session(DictBool::Value(false), DictBool::Value(false)),
            SessionState::Inactive
        );
        assert_eq!(
            classify_macos_session(DictBool::Absent, DictBool::Absent),
            SessionState::Unknown
        );
        assert_eq!(
            classify_macos_session(DictBool::Malformed, DictBool::Absent),
            SessionState::Unknown
        );
        assert_eq!(
            classify_macos_session(DictBool::Value(true), DictBool::Malformed),
            SessionState::Unknown
        );
    }
}
