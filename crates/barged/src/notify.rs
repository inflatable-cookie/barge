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
    /// How long the request still waits for a decision. The notification is
    /// closed after this.
    pub expires_in: std::time::Duration,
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
/// Its [`Board`] knows which request each notification shows, so a decision
/// made somewhere else dismisses that request's notification and no other.
#[cfg(target_os = "linux")]
#[derive(Debug, Default)]
pub struct DesktopNotifier {
    board: Arc<Board>,
}

#[cfg(target_os = "linux")]
impl PairingNotifier for DesktopNotifier {
    fn notify(&self, notice: PairNotification, on_action: ActionCallback) {
        let board = Arc::clone(&self.board);
        // Before the thread starts, so a decision that beats the send is kept.
        board.expect(&notice.request_id);
        let spawned = std::thread::Builder::new()
            .name("barged-notify".to_string())
            .spawn(move || {
                send_freedesktop_notification(&notice, on_action, &board);
                board.forget(&notice.request_id);
            });
        if let Err(error) = spawned {
            eprintln!("barged: cannot start the notification thread: {error}");
        }
    }

    fn close(&self, request_id: &str) {
        let board = Arc::clone(&self.board);
        let request_id = request_id.to_owned();
        // Off this thread: withdrawing waits for a send in progress.
        let spawned = std::thread::Builder::new()
            .name("barged-notify-close".to_string())
            .spawn(move || {
                let Some(id) = board.withdraw(&request_id) else {
                    return;
                };
                futures_lite::future::block_on(async {
                    if let Ok(connection) = zbus::Connection::session().await {
                        close_notification(&connection, id).await;
                    }
                });
            });
        if let Err(error) = spawned {
            eprintln!("barged: cannot start the notification close thread: {error}");
        }
    }
}

/// What is on screen: one notification per group, showing one request.
///
/// Requests in a group replace one another under one notification ID, so only
/// [`Self::withdraw`] for the request it shows may close it. An older request
/// that is decided or expires leaves the newer one's notification alone.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
struct Board {
    groups: std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<Shown>>>>,
    /// Requests with a notification in flight or on screen; `true` once
    /// withdrawn.
    live: std::sync::Mutex<std::collections::HashMap<String, bool>>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
struct Shown {
    order: u64,
    /// The service's notification ID; 0 before the first.
    id: u32,
    /// The request on screen; `None` once its notification was withdrawn.
    request_id: Option<String>,
}

#[cfg(any(target_os = "linux", test))]
impl Board {
    fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// A notification for `request_id` is about to be sent.
    fn expect(&self, request_id: &str) {
        Self::lock(&self.live).insert(request_id.to_owned(), false);
    }

    /// Call `send` with the ID to replace and remember the ID it returns. One
    /// send runs per group at a time. A request that arrives after a later one
    /// is on screen, or that was already decided, is not sent.
    fn show(
        &self,
        notice: &PairNotification,
        send: impl FnOnce(u32) -> Option<u32>,
    ) -> Option<u32> {
        let slot = Arc::clone(
            Self::lock(&self.groups)
                .entry(notice.group.clone())
                .or_default(),
        );
        let mut shown = Self::lock(&slot);
        let withdrawn = Self::lock(&self.live).get(&notice.request_id) == Some(&true);
        if withdrawn || notice.order < shown.order {
            return None;
        }
        let id = send(shown.id)?;
        *shown = Shown {
            order: notice.order,
            id,
            request_id: Some(notice.request_id.clone()),
        };
        Some(id)
    }

    /// `request_id` was decided or expired. Returns the notification to close,
    /// which there is only when the screen still shows this request.
    fn withdraw(&self, request_id: &str) -> Option<u32> {
        if let Some(withdrawn) = Self::lock(&self.live).get_mut(request_id) {
            *withdrawn = true;
        }
        let slots: Vec<_> = Self::lock(&self.groups).values().cloned().collect();
        slots.iter().find_map(|slot| {
            let mut shown = Self::lock(slot);
            if shown.request_id.as_deref() != Some(request_id) {
                return None;
            }
            shown.request_id = None;
            Some(shown.id)
        })
    }

    /// Nothing more will be sent or waited for on behalf of `request_id`.
    fn forget(&self, request_id: &str) {
        Self::lock(&self.live).remove(request_id);
    }
}

/// How long the notification service has to answer before others stop waiting.
#[cfg(target_os = "linux")]
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(target_os = "linux")]
fn send_freedesktop_notification(
    notice: &PairNotification,
    on_action: ActionCallback,
    board: &Board,
) {
    use futures_lite::future::{block_on, FutureExt};

    // Gaming Mode or a headless session has no notification service: every
    // failure here is a quiet no-op.
    let Some((connection, mut signals)) = block_on(listen_for_actions()) else {
        return;
    };
    let Some(notification_id) = board.show(notice, |replaces| {
        block_on(post_notification(&connection, replaces, notice).or(async {
            async_io::Timer::after(SEND_TIMEOUT).await;
            None
        }))
    }) else {
        return;
    };

    // The notification never expires on its own (see `notify_args`), so
    // this thread closes it when the wait ends: an action was taken, the
    // request's lifetime ran out, or no action signal can ever arrive.
    block_on(async {
        if let Some(ref mut stream) = signals {
            wait_for_action(stream, notification_id, notice, &on_action).await;
        } else {
            async_io::Timer::after(notice.expires_in).await;
        }
        if let Some(id) = board.withdraw(&notice.request_id) {
            close_notification(&connection, id).await;
        }
    });
}

/// Wait for an Approve/Deny click on `notification_id` until the request
/// expires.
#[cfg(target_os = "linux")]
async fn wait_for_action(
    stream: &mut zbus::proxy::SignalStream<'static>,
    notification_id: u32,
    notice: &PairNotification,
    on_action: &ActionCallback,
) {
    use futures_lite::future::FutureExt;
    use futures_lite::StreamExt;

    let deadline = std::time::Instant::now() + notice.expires_in;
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

    fn notice(request_id: &str, group: &str, order: u64) -> PairNotification {
        PairNotification {
            request_id: request_id.to_string(),
            client_name: "MacBook".to_string(),
            code: "123456".to_string(),
            group: group.to_string(),
            order,
            expires_in: std::time::Duration::from_secs(600),
        }
    }

    #[test]
    fn notify_args_ask_to_stay_until_closed_and_name_barged() {
        let notice = notice("request-1", "192.0.2.1", 1);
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
        let board = Board::default();
        let (entered, first_is_sending) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let board = &board;
            let first = scope.spawn(move || {
                board.show(&notice("first", "source", 1), |replaces| {
                    entered.send(()).ok()?;
                    wait.recv().ok()?;
                    (replaces == 0).then_some(10)
                })
            });
            first_is_sending.recv().unwrap();
            // However far the first has got, this must see its ID.
            let second = scope.spawn(|| {
                board.show(&notice("second", "source", 2), |replaces| {
                    Some(replaces + 1)
                })
            });
            release.send(()).unwrap();
            assert_eq!(first.join().unwrap(), Some(10));
            assert_eq!(second.join().unwrap(), Some(11));
        });
    }

    #[test]
    fn a_send_that_arrives_after_a_later_request_is_dropped() {
        let board = Board::default();
        let send = |id, group, order, send: fn(u32) -> Option<u32>| {
            board.show(&notice(id, group, order), send)
        };
        assert_eq!(send("b", "source", 2, |_| Some(20)), Some(20));
        assert_eq!(send("a", "source", 1, |_| panic!("sent late")), None);
        assert_eq!(send("x", "other", 1, Some), Some(0));
        // A failed send leaves the one on screen to be replaced.
        assert_eq!(send("c", "source", 3, |_| None), None);
        assert_eq!(send("d", "source", 4, Some), Some(20));
    }

    #[test]
    fn only_the_request_on_screen_can_close_its_groups_notification() {
        let board = Board::default();
        // Two requests from one address share one notification ID.
        for (id, order) in [("older", 1), ("newer", 2)] {
            board.expect(id);
            assert_eq!(
                board.show(&notice(id, "source", order), |_| Some(7)),
                Some(7)
            );
        }
        assert_eq!(
            board.withdraw("older"),
            None,
            "deciding or expiring the older request must leave the newer prompt up"
        );
        assert_eq!(board.withdraw("newer"), Some(7));
        assert_eq!(board.withdraw("newer"), None, "it is closed once");
        assert_eq!(board.withdraw("unknown"), None);
    }

    #[test]
    fn a_request_decided_before_its_notification_is_sent_is_never_shown() {
        let board = Board::default();
        board.expect("quick");
        assert_eq!(board.withdraw("quick"), None, "nothing is on screen yet");
        assert_eq!(
            board.show(&notice("quick", "source", 1), |_| panic!("sent")),
            None
        );
        board.forget("quick");
        assert!(Board::lock(&board.live).is_empty());
    }

    #[test]
    fn a_decision_during_a_send_closes_what_the_send_put_up() {
        let board = Board::default();
        board.expect("racing");
        let (entered, sending) = mpsc::channel();
        let (release, wait) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let board = &board;
            let show = scope.spawn(move || {
                board.show(&notice("racing", "source", 1), |_| {
                    entered.send(()).ok()?;
                    wait.recv().ok()?;
                    Some(9)
                })
            });
            sending.recv().unwrap();
            let close = scope.spawn(|| board.withdraw("racing"));
            release.send(()).unwrap();
            assert_eq!(show.join().unwrap(), Some(9));
            assert_eq!(close.join().unwrap(), Some(9));
        });
    }
}
