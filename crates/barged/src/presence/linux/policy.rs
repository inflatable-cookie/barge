//! The session desktop's own idle-suspend policy, read from GNOME's settings.
//!
//! The presence helper runs in the desktop user's session, so it can read the
//! settings the managed `barge` account cannot. `barged` follows them for the
//! idle hand-back instead of suspending a machine whose desktop is configured
//! never to idle-suspend (docs/knowledge/machines.md, "Keeping awake").

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use super::super::{DesktopPolicy, DesktopPolicyCache};

/// How long one `gsettings` read may take before the policy counts as unknown.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// How often the helper re-reads the desktop's settings. A change is published
/// as soon as the reader sees it.
const POLICY_REFRESH: Duration = Duration::from_secs(60);

/// GNOME's power plugin settings, which `gsd-power` uses for its own idle
/// suspend.
const SCHEMA: &str = "org.gnome.settings-daemon.plugins.power";
const AC_TYPE_KEY: &str = "sleep-inactive-ac-type";
const AC_TIMEOUT_KEY: &str = "sleep-inactive-ac-timeout";

/// Keep `cache` stocked with the desktop's policy in the background, so a
/// presence transition never waits for `gsettings`. `notify` wakes the
/// presence loop when the cached value changes, so the document carries a new
/// policy at once rather than at the next heartbeat. Stops when `stop` is set.
pub(super) fn watch(
    policy: Arc<dyn DesktopPolicy>,
    cache: DesktopPolicyCache,
    stop: Arc<AtomicBool>,
    notify: Arc<dyn Fn() + Send + Sync>,
) {
    let spawned = thread::Builder::new()
        .name("barged-presence-policy".to_string())
        .spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                if refresh(policy.as_ref(), &cache) {
                    notify();
                }
                // Wake in steps so a stopping helper does not leave the reader
                // waiting for a full refresh interval.
                let deadline = Instant::now() + POLICY_REFRESH;
                while !stop.load(Ordering::SeqCst) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(200));
                }
            }
        });
    if let Err(error) = spawned {
        eprintln!("barged presence: cannot start the desktop policy reader: {error}");
    }
}

/// One read of the desktop's policy into the cache, returning whether the value
/// changed. A failed read leaves the last readable value in place.
fn refresh(policy: &dyn DesktopPolicy, cache: &DesktopPolicyCache) -> bool {
    let Some(seconds) = policy.idle_suspend_after_s() else {
        return false;
    };
    let changed = cache.get() != Some(seconds);
    cache.set(seconds);
    changed
}

/// Reads GNOME's AC idle-suspend type and timeout through `gsettings`.
#[derive(Debug, Default)]
pub(crate) struct GsettingsIdlePolicy;

impl DesktopPolicy for GsettingsIdlePolicy {
    fn idle_suspend_after_s(&self) -> Option<u64> {
        let kind = gsettings_get(AC_TYPE_KEY)?;
        let timeout = gsettings_get(AC_TIMEOUT_KEY)?;
        parse_idle_suspend(&kind, &timeout)
    }
}

/// The idle-suspend timeout for the reported `gsettings` values.
///
/// Zero means the desktop never idle-suspends (GNOME's `nothing` type or a zero
/// timeout). A type this daemon does not follow, and output it cannot parse,
/// return `None` so the caller keeps its own default.
fn parse_idle_suspend(kind_output: &str, timeout_output: &str) -> Option<u64> {
    let kind = kind_output.trim().trim_matches('\'');
    match kind {
        "suspend" | "hibernate" => parse_timeout(timeout_output),
        "nothing" => Some(0),
        _ => None,
    }
}

/// `sleep-inactive-ac-timeout` is a signed `int32` in GNOME's schema, which
/// `gsettings` prints as a bare number (`1800`). Its other integer settings are
/// `uint32` and carry a type prefix, so both forms are accepted; a negative or
/// unparsable value is refused rather than guessed at.
fn parse_timeout(output: &str) -> Option<u64> {
    let raw = output.trim();
    let raw = raw
        .strip_prefix("int32 ")
        .or_else(|| raw.strip_prefix("uint32 "))
        .unwrap_or(raw)
        .trim();
    u64::try_from(raw.parse::<i64>().ok()?).ok()
}

/// One `gsettings get`, bounded so a stuck settings service cannot hold the
/// presence helper's publish path.
fn gsettings_get(key: &str) -> Option<String> {
    let mut child = Command::new("gsettings")
        .args(["get", SCHEMA, key])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + READ_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return None,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
    let mut output = String::new();
    child.stdout.take()?.read_to_string(&mut output).ok()?;
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_desktop_timeout_is_read_from_its_type_and_value() {
        // Real `gsettings get` output: the signed timeout prints bare, the
        // type prints quoted.
        assert_eq!(parse_idle_suspend("'suspend'\n", "1800\n"), Some(1800));
        assert_eq!(parse_idle_suspend("'hibernate'", "7200"), Some(7200));
        // A zero timeout means never, as `nothing` does.
        assert_eq!(parse_idle_suspend("'suspend'", "0"), Some(0));
        assert_eq!(parse_idle_suspend("'nothing'", "0"), Some(0));
        assert_eq!(parse_idle_suspend("'nothing'", "1800"), Some(0));
        // An explicit type prefix (as `gsettings` prints unsigned settings) is
        // accepted too.
        assert_eq!(parse_idle_suspend("'suspend'", "int32 900"), Some(900));
        assert_eq!(parse_idle_suspend("'suspend'", "uint32 900"), Some(900));
    }

    #[test]
    fn a_read_keeps_the_last_readable_value() {
        struct Fake(Option<u64>);
        impl DesktopPolicy for Fake {
            fn idle_suspend_after_s(&self) -> Option<u64> {
                self.0
            }
        }

        let cache = DesktopPolicyCache::default();
        assert_eq!(cache.get(), None);
        // Only a changed value is reported, so the presence loop is not woken
        // for an unchanged policy.
        assert!(refresh(&Fake(Some(1800)), &cache));
        assert_eq!(cache.get(), Some(1800));
        assert!(!refresh(&Fake(Some(1800)), &cache));
        // A failed read does not erase what was last read.
        assert!(!refresh(&Fake(None), &cache));
        assert_eq!(cache.get(), Some(1800));
        assert!(refresh(&Fake(Some(0)), &cache));
        assert_eq!(cache.get(), Some(0));
    }

    #[test]
    fn a_policy_this_cannot_follow_is_unknown() {
        assert_eq!(parse_idle_suspend("'blank'", "300"), None);
        assert_eq!(parse_idle_suspend("'shutdown'", "300"), None);
        assert_eq!(parse_idle_suspend("'interactive'", "30"), None);
        assert_eq!(parse_idle_suspend("'suspend'", "-1"), None);
        assert_eq!(parse_idle_suspend("'suspend'", "1.5"), None);
        assert_eq!(parse_idle_suspend("'suspend'", "never"), None);
        assert_eq!(parse_idle_suspend("'suspend'", ""), None);
        assert_eq!(parse_idle_suspend("", ""), None);
    }
}
