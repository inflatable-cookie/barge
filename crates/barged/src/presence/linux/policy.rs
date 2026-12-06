//! The session desktop's own idle-suspend policy, read from GNOME's settings.
//!
//! The presence helper runs in the desktop user's session, so it can read the
//! settings the managed `barge` account cannot. `barged` follows them for the
//! idle hand-back instead of suspending a machine whose desktop is configured
//! never to idle-suspend (docs/knowledge/machines.md, "Keeping awake").

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use super::super::DesktopPolicy;

/// How long one `gsettings` read may take before the policy counts as unknown.
const READ_TIMEOUT: Duration = Duration::from_secs(2);

/// GNOME's power plugin settings, which `gsd-power` uses for its own idle
/// suspend.
const SCHEMA: &str = "org.gnome.settings-daemon.plugins.power";
const AC_TYPE_KEY: &str = "sleep-inactive-ac-type";
const AC_TIMEOUT_KEY: &str = "sleep-inactive-ac-timeout";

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
        "suspend" | "hibernate" => timeout_output
            .trim()
            .strip_prefix("uint32 ")?
            .trim()
            .parse()
            .ok(),
        "nothing" => Some(0),
        _ => None,
    }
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
        assert_eq!(parse_idle_suspend("'suspend'\n", "uint32 900\n"), Some(900));
        assert_eq!(parse_idle_suspend("'hibernate'", "uint32 60"), Some(60));
        // A zero timeout means never, as `nothing` does.
        assert_eq!(parse_idle_suspend("'suspend'", "uint32 0"), Some(0));
        assert_eq!(parse_idle_suspend("'nothing'", "uint32 0"), Some(0));
        assert_eq!(parse_idle_suspend("'nothing'", "uint32 900"), Some(0));
    }

    #[test]
    fn a_policy_this_cannot_follow_is_unknown() {
        assert_eq!(parse_idle_suspend("'blank'", "uint32 300"), None);
        assert_eq!(parse_idle_suspend("'shutdown'", "uint32 300"), None);
        assert_eq!(parse_idle_suspend("'interactive'", "uint32 30"), None);
        assert_eq!(parse_idle_suspend("'suspend'", "900"), None);
        assert_eq!(parse_idle_suspend("", ""), None);
    }
}
