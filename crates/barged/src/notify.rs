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

    /// Close the notification showing `request_id`, if one is on screen.
    /// Called when the request was decided somewhere else (this machine's
    /// terminal, another client), so the notification does not outlive it.
    fn close(&self, _request_id: &str) {}
}

/// The application name sent with every pairing notification. It is also
/// the icon name and the `desktop-entry` hint, so a notification service
/// that looks the sender up by desktop entry (quickshell does, for its
/// history view) finds `barged` instead of a blank name. The shipped
/// `packaging/barged/barged.desktop` entry is what it looks up.
#[cfg(any(target_os = "linux", test))]
const APP_NAME: &str = "barged";
/// `urgency` hint byte for a critical notification: it stays on screen
/// instead of auto-expiring on services that honour the hint.
#[cfg(any(target_os = "linux", test))]
const URGENCY_CRITICAL: u8 = 2;
/// `expire_timeout` asking the service to keep the notification until it
/// is closed: 0 means "never expire" in the freedesktop specification.
/// `barged` closes it explicitly when the request is decided or expires.
#[cfg(any(target_os = "linux", test))]
const EXPIRE_NEVER_MS: i32 = 0;

/// What a pairing notification asks the service for. Built without D-Bus
/// types so tests can check the request on any platform; the Linux sender
/// turns the hints into variants.
#[cfg(any(target_os = "linux", test))]
struct NotifyArgs<'a> {
    app_name: &'a str,
    app_icon: &'a str,
    summary: String,
    body: String,
    urgency: u8,
    desktop_entry: &'a str,
    expire_timeout_ms: i32,
}

#[cfg(any(target_os = "linux", test))]
fn notify_args(notice: &PairNotification) -> NotifyArgs<'_> {
    NotifyArgs {
        app_name: APP_NAME,
        app_icon: APP_NAME,
        summary: format!("{} wants to pair", notice.client_name),
        body: format!("Verification code: {}", notice.code),
        urgency: URGENCY_CRITICAL,
        desktop_entry: APP_NAME,
        expire_timeout_ms: EXPIRE_NEVER_MS,
    }
}

/// Session-bus `org.freedesktop.Notifications` notifier (Linux only).
///
/// Remembers which notification ID shows each request, so [`Self::close`]
/// can dismiss it when the request is decided somewhere else.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct DesktopNotifier {
    shown: Arc<std::sync::Mutex<std::collections::HashMap<String, u32>>>,
}

#[cfg(target_os = "linux")]
impl PairingNotifier for DesktopNotifier {
    fn notify(&self, notice: PairNotification, on_action: ActionCallback) {
        let shown = Arc::clone(&self.shown);
        std::thread::Builder::new()
            .name("barged-notify".to_string())
            .spawn(move || {
                send_freedesktop_notification(&notice, on_action, &shown);
            })
            .ok();
    }

    fn close(&self, request_id: &str) {
        let id = self
            .shown
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(request_id);
        let Some(id) = id else {
            return;
        };
        std::thread::Builder::new()
            .name("barged-notify-close".to_string())
            .spawn(move || {
                futures_lite::future::block_on(async {
                    if let Ok(connection) = zbus::Connection::session().await {
                        close_notification(&connection, id).await;
                    }
                });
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
fn send_freedesktop_notification(
    notice: &PairNotification,
    on_action: ActionCallback,
    shown_by_request: &Arc<std::sync::Mutex<std::collections::HashMap<String, u32>>>,
) {
    use futures_lite::future::{block_on, FutureExt};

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
    shown_by_request
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(notice.request_id.clone(), notification_id);

    // The notification never expires on its own (see `notify_args`), so
    // this thread closes it when the wait ends: an action was taken, the
    // request's lifetime ran out, or no action signal can ever arrive.
    block_on(async {
        let wait = std::time::Duration::from_secs(125);
        if let Some(ref mut stream) = signals {
            wait_for_action(stream, notification_id, notice, &on_action, wait).await;
        } else {
            async_io::Timer::after(wait).await;
        }
        shown_by_request
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&notice.request_id);
        close_notification(&connection, notification_id).await;
    });
}

/// Wait for an Approve/Deny click on `notification_id`, at most `wait`.
#[cfg(target_os = "linux")]
async fn wait_for_action(
    stream: &mut zbus::proxy::SignalStream<'static>,
    notification_id: u32,
    notice: &PairNotification,
    on_action: &ActionCallback,
    wait: std::time::Duration,
) {
    use futures_lite::future::FutureExt;
    use futures_lite::StreamExt;

    let deadline = std::time::Instant::now() + wait;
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

    let args = notify_args(notice);
    let actions = vec!["approve", "Approve", "deny", "Deny"];
    let hints: std::collections::HashMap<&str, Variant<'_>> = std::collections::HashMap::from([
        ("urgency", Variant::new(args.urgency)),
        ("desktop-entry", Variant::new(args.desktop_entry)),
    ]);
    let reply = connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "Notify",
            &(
                args.app_name,
                replaces,
                args.app_icon,
                args.summary.as_str(),
                args.body.as_str(),
                actions,
                hints,
                args.expire_timeout_ms,
            ),
        )
        .await
        .ok()?;
    reply.body().deserialize().ok()
}

/// Ask the service to take notification `id` down. Best effort: an unknown
/// or already-closed ID is an error reply the caller ignores.
#[cfg(target_os = "linux")]
async fn close_notification(connection: &zbus::Connection, id: u32) {
    let _ = connection
        .call_method(
            Some("org.freedesktop.Notifications"),
            "/org/freedesktop/Notifications",
            Some("org.freedesktop.Notifications"),
            "CloseNotification",
            &(id,),
        )
        .await;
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
    fn notify_args_ask_to_stay_until_closed_and_name_barged() {
        let notice = PairNotification {
            request_id: "request-1".to_string(),
            client_name: "MacBook".to_string(),
            code: "123456".to_string(),
            group: "192.0.2.1".to_string(),
            order: 1,
        };
        let args = notify_args(&notice);
        assert_eq!(args.app_name, "barged");
        assert_eq!(args.app_icon, "barged");
        assert_eq!(args.desktop_entry, "barged");
        assert_eq!(args.urgency, URGENCY_CRITICAL);
        assert_eq!(args.urgency, 2, "critical urgency does not auto-expire");
        assert_eq!(
            args.expire_timeout_ms, 0,
            "0 asks the service never to expire it"
        );
        assert!(args.summary.contains("MacBook"), "{}", args.summary);
        assert!(args.body.contains("123456"), "{}", args.body);
    }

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
