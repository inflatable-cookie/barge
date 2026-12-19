//! What `barge machine pair` tells the person while it waits for the other
//! machine to approve.

use std::time::Duration;

/// Shown with the code: what to compare, where to approve, and how long is
/// left.
pub(crate) fn instructions(machine: &str, code: &str, left: Duration) -> String {
    format!(
        "pairing code for {machine}: {code}\n\
         Check that {machine} shows the same code, then approve it there: \
         use its notification, or run\n  barged pair\n\
         Waiting for approval; {} left.",
        time_left(left)
    )
}

/// The request ran out on the machine before anyone decided it.
pub(crate) fn expired(machine: &str) -> String {
    format!(
        "pairing request for {machine} expired before it was approved; \
         run `barge machine pair {machine}` to try again with a new code"
    )
}

/// This command stopped waiting, so the request may still be pending there.
pub(crate) fn gave_up(machine: &str) -> String {
    format!(
        "pairing request for {machine} timed out; run `barge machine pair {machine}` \
         to try again, and do not approve the old code"
    )
}

/// Reports the time left each time another whole minute has gone.
pub(crate) struct Countdown {
    /// Minutes, rounded up, at the last report.
    minutes: u64,
}

impl Countdown {
    pub(crate) fn new(left: Duration) -> Self {
        Self {
            minutes: whole_seconds(left).div_ceil(60),
        }
    }

    pub(crate) fn line(&mut self, left: Duration) -> Option<String> {
        let seconds = whole_seconds(left);
        if seconds == 0 || seconds > self.minutes.saturating_sub(1) * 60 {
            return None;
        }
        self.minutes = seconds.div_ceil(60);
        Some(format!("{} left to approve.", time_left(left)))
    }
}

/// `left` rounded up to the next second.
fn whole_seconds(left: Duration) -> u64 {
    left.as_secs() + u64::from(left.subsec_nanos() > 0)
}

fn time_left(left: Duration) -> String {
    let seconds = whole_seconds(left);
    let plural = |count: u64, unit: &str| {
        let ending = if count == 1 { "" } else { "s" };
        format!("{count} {unit}{ending}")
    };
    match (seconds / 60, seconds % 60) {
        (0, rest) => plural(rest, "second"),
        (minutes, 0) => plural(minutes, "minute"),
        (minutes, rest) => format!("{} {}", plural(minutes, "minute"), plural(rest, "second")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instructions_name_the_machine_code_command_and_time_left() {
        let text = instructions("pc", "123456", Duration::from_secs(600));
        assert!(text.starts_with("pairing code for pc: 123456\n"), "{text}");
        assert!(text.contains("Check that pc shows the same code"), "{text}");
        assert!(text.contains("\n  barged pair\n"), "{text}");
        assert!(text.ends_with("10 minutes left."), "{text}");
    }

    #[test]
    fn countdown_reports_once_for_each_minute_that_passes() {
        let mut countdown = Countdown::new(Duration::from_secs(150));
        let mut at = |millis| countdown.line(Duration::from_millis(millis));
        assert_eq!(at(150_000), None);
        assert_eq!(at(120_400), None);
        assert_eq!(at(119_800).as_deref(), Some("2 minutes left to approve."));
        assert_eq!(at(61_000), None);
        assert_eq!(at(59_900).as_deref(), Some("1 minute left to approve."));
        assert_eq!(at(30_000), None);
        assert_eq!(at(0), None);
    }

    #[test]
    fn time_left_rounds_up_to_the_second() {
        for (millis, text) in [
            (599_200, "10 minutes"),
            (90_000, "1 minute 30 seconds"),
            (60_000, "1 minute"),
            (1_000, "1 second"),
            (0, "0 seconds"),
        ] {
            assert_eq!(time_left(Duration::from_millis(millis)), text);
        }
    }
}
