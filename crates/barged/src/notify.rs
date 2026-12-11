//! Desktop notification for incoming pairing requests through
//! `org.freedesktop.Notifications` on the session bus.
//!
//! Hidden behind [`PairingNotifier`] so tests exercise the pairing/approval
//! flow deterministically without D-Bus. When no notification service is
//! running (for example in SteamOS Gaming Mode), notification is a quiet no-op.

use std::sync::Arc;

/// Details sent to the desktop notification service for a new pairing request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairNotification {
    pub request_id: String,
    pub client_name: String,
    pub code: String,
    /// Notifications with the same group replace one another, so a source
    /// that asks repeatedly keeps one on screen.
    pub group: String,
    /// Within a group, a later request has a higher order.
    pub order: u64,
}

/// Action clicked by the operator on a pairing notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairAction {
    Approve,
    Deny,
}

/// Callback invoked when the operator acts on a notification.
pub type ActionCallback = Arc<dyn Fn(&str, PairAction) + Send + Sync>;

/// Sends pairing notifications with Approve and Deny actions.
pub trait PairingNotifier: Send + Sync + 'static {
    fn notify(&self, notice: PairNotification, on_action: ActionCallback);
}

/// Session-bus `org.freedesktop.Notifications` notifier (Linux only).
#[cfg(target_os = "linux")]
#[derive(Debug, Default, Clone, Copy)]
pub struct DesktopNotifier;

#[cfg(target_os = "linux")]
impl PairingNotifier for DesktopNotifier {
    fn notify(&self, notice: PairNotification, on_action: ActionCallback) {
        std::thread::Builder::new()
            .name("barged-notify".to_string())
            .spawn(move || {
                send_freedesktop_notification(&notice, on_action);
            })
            .ok();
    }
}

/// The notification each group has on screen.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
struct Replacements(
    std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<Shown>>>>,
);

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default, Clone, Copy)]
struct Shown {
    order: u64,
    /// The service's notification ID; 0 before the first.
    id: u32,
}

#[cfg(any(target_os = "linux", test))]
impl Replacements {
    /// Call `send` with the ID to replace and remember the ID it returns. One
    /// send runs per group at a time, and one that arrives after a later
    /// request is on screen is dropped.
    fn show(&self, group: &str, order: u64, send: impl FnOnce(u32) -> Option<u32>) -> Option<u32> {
        let slot = Arc::clone(
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(group.to_owned())
                .or_default(),
        );
        let mut shown = slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if order < shown.order {
            return None;
        }
        let id = send(shown.id)?;
        *shown = Shown { order, id };
        Some(id)
    }
}

/// How long the notification service has to answer before others stop waiting.
#[cfg(target_os = "linux")]
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "linux")]
fn send_freedesktop_notification(notice: &PairNotification, on_action: ActionCallback) {
    use futures_lite::future::{block_on, FutureExt};
    use futures_lite::StreamExt;

    static SHOWN: std::sync::OnceLock<Replacements> = std::sync::OnceLock::new();

    // Gaming Mode or a headless session has no notification service: every
    // failure here is a quiet no-op.
    let Some((connection, mut signals)) = block_on(listen_for_actions()) else {
        return;
    };
    let Some(notification_id) =
        SHOWN
            .get_or_init(Replacements::default)
            .show(&notice.group, notice.order, |replaces| {
                block_on(post_notification(&connection, replaces, notice).or(async {
                    async_io::Timer::after(SEND_TIMEOUT).await;
                    None
                }))
            })
    else {
        return;
    };

    block_on(async {
        let Some(ref mut stream) = signals else {
            return;
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(125);
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let next = async { stream.next().await }
                .race(async {
                    async_io::Timer::after(remaining).await;
                    None
                })
                .await;
            let Some(signal) = next else {
                break;
            };
            let Ok((id, action_key)): std::result::Result<(u32, String), _> =
                signal.body().deserialize()
            else {
                continue;
            };
            if id != notification_id {
                continue;
            }
            match action_key.as_str() {
                "approve" => {
                    on_action(&notice.request_id, PairAction::Approve);
                    break;
                }
                "deny" => {
                    on_action(&notice.request_id, PairAction::Deny);
                    break;
                }
                _ => {}
            }
        }
    });
}

/// A session-bus connection with its `ActionInvoked` signals, subscribed
/// before anything is shown so that no click is missed.
#[cfg(target_os = "linux")]
async fn listen_for_actions(
) -> Option<(zbus::Connection, Option<zbus::proxy::SignalStream<'static>>)> {
    let connection = zbus::Connection::session().await.ok()?;
    let proxy = zbus::Proxy::new(
        &connection,
        "org.freedesktop.Notifications",
        "/org/freedesktop/Notifications",
        "org.freedesktop.Notifications",
    )
    .await
    .ok()?;
    let signals = proxy.receive_signal("ActionInvoked").await.ok();
    Some((connection, signals))
}

/// Show `notice`, in place of notification `replaces` unless that is 0.
#[cfg(target_os = "linux")]
async fn post_notification(
    connection: &zbus::Connection,
    replaces: u32,
    notice: &PairNotification,
) -> Option<u32> {
    use zbus::wire::Variant;

    let summary = format!("{} wants to pair", notice.client_name);
    let body = format!("Verification code: {}", notice.code);
    let actions = vec!["approve", "Approve", "deny", "Deny"];
    let hints: std::collections::HashMap<&str, Variant<'_>> = Default::default();
    let reply = connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                "barged",
                replaces,
                "",
                summary.as_str(),
                body.as_str(),
                actions,
                hints,
                120_000_i32,
            ),
        )
        .await
        .ok()?;
    reply.body().deserialize().ok()
}

/// Non-Linux no-op notifier.
#[cfg(not(target_os = "linux"))]
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopNotifier;

#[cfg(not(target_os = "linux"))]
impl PairingNotifier for NoopNotifier {
    fn notify(&self, _notice: PairNotification, _on_action: ActionCallback) {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[test]
    fn concurrent_sends_for_a_group_replace_one_another_in_order() {
        let shown = Replacements::default();
        let (entered, first_is_sending) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let shown = &shown;
            let first = scope.spawn(move || {
                shown.show("source", 1, |replaces| {
                    entered.send(()).ok()?;
                    wait.recv().ok()?;
                    (replaces == 0).then_some(10)
                })
            });
            first_is_sending.recv().unwrap();
            // However far the first has got, this must see its ID.
            let second = scope.spawn(|| shown.show("source", 2, |replaces| Some(replaces + 1)));
            release.send(()).unwrap();
            assert_eq!(first.join().unwrap(), Some(10));
            assert_eq!(second.join().unwrap(), Some(11));
        });
    }

    #[test]
    fn a_send_that_arrives_after_a_later_request_is_dropped() {
        let shown = Replacements::default();
        assert_eq!(shown.show("source", 2, |_| Some(20)), Some(20));
        assert_eq!(shown.show("source", 1, |_| panic!("sent late")), None);
        assert_eq!(shown.show("other", 1, Some), Some(0));
        // A failed send leaves the one on screen to be replaced.
        assert_eq!(shown.show("source", 3, |_| None), None);
        assert_eq!(shown.show("source", 4, Some), Some(20));
    }
}
