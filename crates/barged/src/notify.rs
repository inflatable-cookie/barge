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

/// How a pairing request ended, or how an action on its notification resolved.
/// Its notification shows this briefly before it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairOutcome {
    Approved,
    Denied,
    /// Nobody decided it before its lifetime ran out.
    Expired,
    /// The decision failed to save or no longer applied. The request may still
    /// be pending and decidable in a terminal.
    Failed,
    /// A newer request from the same source replaced the notification, so the
    /// action was ignored.
    Superseded,
}

/// Callback invoked when the operator acts on a notification. It returns what
/// actually happened, so the notification reports that rather than the click.
pub type ActionCallback = Arc<dyn Fn(&str, PairAction) -> PairOutcome + Send + Sync>;

/// Sends pairing notifications with Approve and Deny actions.
pub trait PairingNotifier: Send + Sync + 'static {
    fn notify(&self, notice: PairNotification, on_action: ActionCallback);

    /// `request_id` was decided somewhere other than its notification: this
    /// machine's terminal, or another client. If its notification is still on
    /// screen, it shows `outcome` for a moment, then closes.
    fn settle(&self, _request_id: &str, _outcome: PairOutcome) {}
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
/// `urgency` hint byte for a low notification, used for outcomes.
#[cfg(any(target_os = "linux", test))]
const URGENCY_LOW: u8 = 0;
/// `expire_timeout` asking the service to keep the notification until it
/// is closed: 0 means "never expire" in the freedesktop specification.
/// `barged` closes it explicitly when the request is decided or expires.
#[cfg(any(target_os = "linux", test))]
const EXPIRE_NEVER_MS: i32 = 0;
/// How long an outcome stays on screen before `barged` closes it. The same
/// time is the outcome's own expiry, for services that honour it.
#[cfg(any(target_os = "linux", test))]
const OUTCOME_HOLD_MS: u64 = 5_000;
/// The action buttons of a pairing request, as the specification sends them:
/// key and label pairs, flattened.
#[cfg(any(target_os = "linux", test))]
const PAIR_ACTIONS: &[&str] = &["approve", "Approve", "deny", "Deny"];

/// What a notification asks the service for. Built without D-Bus types so
/// tests can check the request on any platform; the Linux sender turns the
/// hints into variants.
#[cfg(any(target_os = "linux", test))]
struct NotifyArgs {
    app_name: &'static str,
    app_icon: &'static str,
    summary: String,
    body: String,
    actions: &'static [&'static str],
    urgency: u8,
    transient: bool,
    desktop_entry: &'static str,
    expire_timeout_ms: i32,
}

/// The notification for a new pairing request.
#[cfg(any(target_os = "linux", test))]
fn notify_args(notice: &PairNotification) -> NotifyArgs {
    NotifyArgs {
        app_name: APP_NAME,
        app_icon: APP_NAME,
        summary: format!("{} wants to pair", notice.client_name),
        body: format!("Verification code: {}", notice.code),
        actions: PAIR_ACTIONS,
        urgency: URGENCY_CRITICAL,
        transient: false,
        desktop_entry: APP_NAME,
        expire_timeout_ms: EXPIRE_NEVER_MS,
    }
}

/// What replaces a request's notification once the request has ended. It
/// names the device and the outcome, never the code, has no buttons, and asks
/// to be dropped after [`OUTCOME_HOLD_MS`].
#[cfg(any(target_os = "linux", test))]
fn outcome_args(outcome: PairOutcome, client_name: &str) -> NotifyArgs {
    let (summary, body) = match outcome {
        PairOutcome::Approved => ("Pairing approved", client_name.to_string()),
        PairOutcome::Denied => ("Pairing denied", client_name.to_string()),
        PairOutcome::Expired => ("Pairing request expired", client_name.to_string()),
        PairOutcome::Failed => (
            "Pairing decision failed",
            format!("{client_name}\nRun `barged pair` on this machine to decide it."),
        ),
        PairOutcome::Superseded => (
            "Pairing request superseded",
            format!("{client_name}\nA newer request replaced this notification."),
        ),
    };
    NotifyArgs {
        app_name: APP_NAME,
        app_icon: APP_NAME,
        summary: summary.to_string(),
        body,
        actions: &[],
        urgency: URGENCY_LOW,
        transient: true,
        desktop_entry: APP_NAME,
        expire_timeout_ms: OUTCOME_HOLD_MS as i32,
    }
}

/// Session-bus `org.freedesktop.Notifications` notifier (Linux only).
///
/// Its [`Board`] knows which request each notification shows, so a decision
/// made somewhere else ends that request's notification and no other.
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

    fn settle(&self, request_id: &str, outcome: PairOutcome) {
        let board = Arc::clone(&self.board);
        let request_id = request_id.to_owned();
        // Off this thread: replacing waits for a send in progress.
        let spawned = std::thread::Builder::new()
            .name("barged-notify-settle".to_string())
            .spawn(move || {
                let connection = futures_lite::future::block_on(zbus::Connection::session()).ok();
                end_card(&board, connection.as_ref(), &request_id, outcome);
            });
        if let Err(error) = spawned {
            eprintln!("barged: cannot start the notification settle thread: {error}");
        }
    }
}

/// What is on screen: one notification per group, showing one request.
///
/// Requests in a group replace one another under one notification ID, so only
/// [`Self::end`] for the request it shows may end it. An older request that is
/// decided or expires leaves the newer one's notification alone.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
struct Board {
    groups: std::sync::Mutex<std::collections::HashMap<String, Arc<std::sync::Mutex<Shown>>>>,
    /// Requests with a notification in flight or on screen; `true` once
    /// ended.
    live: std::sync::Mutex<std::collections::HashMap<String, bool>>,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default)]
struct Shown {
    order: u64,
    /// The service's notification ID; 0 before the first, and after a close.
    id: u32,
    /// The request on screen; `None` once it ended and its outcome took over.
    request_id: Option<String>,
    client_name: String,
    /// Counts every change to what the card shows: a new request, or an
    /// ending. A delayed close checks it to leave a newer card alone.
    revision: u64,
}

/// An ended request's card, showing its outcome, and the revision that
/// outcome left it at.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug)]
struct Ended {
    slot: Arc<std::sync::Mutex<Shown>>,
    id: u32,
    revision: u64,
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
    /// is on screen, or that already ended, is not sent.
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
        let ended = Self::lock(&self.live).get(&notice.request_id) == Some(&true);
        if ended || notice.order < shown.order {
            return None;
        }
        let id = send(shown.id)?;
        let revision = shown.revision + 1;
        *shown = Shown {
            order: notice.order,
            id,
            request_id: Some(notice.request_id.clone()),
            client_name: notice.client_name.clone(),
            revision,
        };
        Some(id)
    }

    /// `request_id` was decided or expired. If the screen shows it, `outcome`
    /// is put in its place, under the card's lock so a newer request cannot
    /// slip in between. Returns the card for [`Self::close_if_unchanged`].
    /// Otherwise nothing is on screen and `show_outcome` is not called.
    fn end(&self, request_id: &str, show_outcome: impl FnOnce(u32, &str)) -> Option<Ended> {
        if let Some(ended) = Self::lock(&self.live).get_mut(request_id) {
            *ended = true;
        }
        let slots: Vec<_> = Self::lock(&self.groups).values().cloned().collect();
        for slot in slots {
            let mut shown = Self::lock(&slot);
            if shown.request_id.as_deref() != Some(request_id) {
                continue;
            }
            shown.request_id = None;
            shown.revision += 1;
            show_outcome(shown.id, &shown.client_name);
            return Some(Ended {
                slot: Arc::clone(&slot),
                id: shown.id,
                revision: shown.revision,
            });
        }
        None
    }

    /// Close the card `ended` left, unless a newer request has taken it since.
    /// The card stays locked while it closes, so a newer request waits for the
    /// close and then shows as usual.
    fn close_if_unchanged(&self, ended: &Ended, close: impl FnOnce(u32)) {
        let mut shown = Self::lock(&ended.slot);
        if shown.revision != ended.revision {
            return;
        }
        close(ended.id);
        shown.id = 0;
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
    use futures_lite::future::block_on;

    // Gaming Mode or a headless session has no notification service: every
    // failure here is a quiet no-op.
    let Some((connection, mut signals)) = block_on(listen_for_actions()) else {
        return;
    };
    let Some(notification_id) = board.show(notice, |replaces| {
        block_on(post_bounded(&connection, replaces, &notify_args(notice)))
    }) else {
        return;
    };

    // The notification never expires on its own (see `notify_args`), so this
    // thread ends it when the wait does: an action was taken, the request's
    // lifetime ran out, or no action signal can ever arrive.
    let outcome = block_on(async {
        if let Some(ref mut stream) = signals {
            wait_for_action(stream, notification_id, notice, &on_action).await
        } else {
            async_io::Timer::after(notice.expires_in).await;
            PairOutcome::Expired
        }
    });
    end_card(board, Some(&connection), &notice.request_id, outcome);
}

/// Put `outcome` on the card of `request_id`, if the screen shows that
/// request. The card then holds the outcome for [`OUTCOME_HOLD_MS`] and is
/// closed, unless a newer request has taken it over by then.
#[cfg(target_os = "linux")]
fn end_card(
    board: &Board,
    connection: Option<&zbus::Connection>,
    request_id: &str,
    outcome: PairOutcome,
) {
    use futures_lite::future::block_on;

    let Some(ended) = board.end(request_id, |id, client_name| {
        if let Some(connection) = connection {
            let args = outcome_args(outcome, client_name);
            block_on(post_bounded(connection, id, &args));
        }
    }) else {
        return;
    };
    let Some(connection) = connection else {
        return;
    };
    block_on(async_io::Timer::after(std::time::Duration::from_millis(
        OUTCOME_HOLD_MS,
    )));
    board.close_if_unchanged(&ended, |id| {
        block_on(close_notification(connection, id));
    });
}

/// Wait for an Approve/Deny click on `notification_id` until the request
/// expires, and report how the request ended.
#[cfg(target_os = "linux")]
async fn wait_for_action(
    stream: &mut zbus::proxy::SignalStream<'static>,
    notification_id: u32,
    notice: &PairNotification,
    on_action: &ActionCallback,
) -> PairOutcome {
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
            "approve" => return on_action(&notice.request_id, PairAction::Approve),
            "deny" => return on_action(&notice.request_id, PairAction::Deny),
            _ => {}
        }
    }
    PairOutcome::Expired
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

/// [`post_notification`], giving up after [`SEND_TIMEOUT`] so a service that
/// never answers does not hold up the group.
#[cfg(target_os = "linux")]
async fn post_bounded(
    connection: &zbus::Connection,
    replaces: u32,
    args: &NotifyArgs,
) -> Option<u32> {
    use futures_lite::future::FutureExt;

    post_notification(connection, replaces, args)
        .or(async {
            async_io::Timer::after(SEND_TIMEOUT).await;
            None
        })
        .await
}

/// Show `args` in place of notification `replaces` unless that is 0.
#[cfg(target_os = "linux")]
async fn post_notification(
    connection: &zbus::Connection,
    replaces: u32,
    args: &NotifyArgs,
) -> Option<u32> {
    use zbus::wire::Variant;

    let hints: std::collections::HashMap<&str, Variant<'_>> = std::collections::HashMap::from([
        ("urgency", Variant::new(args.urgency)),
        ("transient", Variant::new(args.transient)),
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
                args.actions.to_vec(),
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
    fn notify_args_ask_to_stay_until_closed_and_offer_approve_or_deny() {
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
        assert_eq!(args.actions, ["approve", "Approve", "deny", "Deny"]);
        assert!(!args.transient);
        assert!(args.summary.contains("MacBook"), "{}", args.summary);
        assert!(args.body.contains("123456"), "{}", args.body);
    }

    #[test]
    fn each_outcome_names_the_device_and_has_no_buttons_or_code() {
        let cases = [
            (PairOutcome::Approved, "Pairing approved"),
            (PairOutcome::Denied, "Pairing denied"),
            (PairOutcome::Expired, "Pairing request expired"),
            (PairOutcome::Failed, "Pairing decision failed"),
            (PairOutcome::Superseded, "Pairing request superseded"),
        ];
        for (outcome, summary) in cases {
            let args = outcome_args(outcome, "MacBook");
            assert_eq!(args.summary, summary);
            assert!(args.body.contains("MacBook"), "{summary}: {}", args.body);
            assert!(!args.body.contains("123456"), "{summary}: no code");
            assert!(args.actions.is_empty(), "{summary}: no buttons");
            assert_eq!(args.urgency, 0, "{summary}: low urgency");
            assert!(args.transient, "{summary}: transient");
            assert_eq!(args.expire_timeout_ms, 5_000, "{summary}: 5 s expiry");
            assert_eq!(args.app_name, "barged");
            assert_eq!(args.desktop_entry, "barged");
        }
    }

    #[test]
    fn a_failed_decision_says_so_with_a_next_step_and_never_claims_approval() {
        let args = outcome_args(PairOutcome::Failed, "MacBook");
        assert_eq!(args.summary, "Pairing decision failed");
        assert!(args.body.contains("barged pair"), "{}", args.body);
        let text = format!("{} {}", args.summary, args.body).to_ascii_lowercase();
        assert!(!text.contains("approved"), "{text}");
        assert!(!text.contains("denied"), "{text}");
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
    fn only_the_request_on_screen_can_end_its_groups_card() {
        let board = Board::default();
        // Two requests from one address share one notification ID.
        for (id, order) in [("older", 1), ("newer", 2)] {
            board.expect(id);
            assert_eq!(
                board.show(&notice(id, "source", order), |_| Some(7)),
                Some(7)
            );
        }
        assert!(
            board
                .end("older", |_, _| panic!(
                    "the newer prompt must not be replaced"
                ))
                .is_none(),
            "deciding or expiring the older request must leave the newer prompt up"
        );
        assert_eq!(
            board
                .end("newer", |id, client| {
                    assert_eq!(id, 7);
                    assert_eq!(client, "MacBook");
                })
                .map(|ended| ended.id),
            Some(7)
        );
        assert!(
            board.end("newer", |_, _| panic!("ended once")).is_none(),
            "it is ended once"
        );
        assert!(board.end("unknown", |_, _| panic!("unknown")).is_none());
    }

    #[test]
    fn a_delayed_close_leaves_a_newer_request_on_the_card_alone() {
        let board = Board::default();
        board.expect("older");
        assert_eq!(
            board.show(&notice("older", "source", 1), |_| Some(7)),
            Some(7)
        );
        let older = board
            .end("older", |id, _| assert_eq!(id, 7))
            .expect("the older card is on screen");
        // A newer request arrives while the outcome is held and takes the card.
        board.expect("newer");
        assert_eq!(
            board.show(&notice("newer", "source", 2), |replaces| {
                assert_eq!(replaces, 7, "it replaces the outcome in place");
                Some(7)
            }),
            Some(7)
        );
        let mut closed = Vec::new();
        board.close_if_unchanged(&older, |id| closed.push(id));
        assert!(closed.is_empty(), "the newer prompt must stay up");
        // It is still the card: ending the newer request closes it.
        let newer = board
            .end("newer", |_, _| {})
            .expect("the newer card is on screen");
        board.close_if_unchanged(&newer, |id| closed.push(id));
        assert_eq!(closed, [7]);
    }

    #[test]
    fn an_outcome_is_closed_when_no_newer_request_took_the_card() {
        let board = Board::default();
        board.expect("alone");
        assert_eq!(
            board.show(&notice("alone", "source", 1), |_| Some(4)),
            Some(4)
        );
        let ended = board
            .end("alone", |id, _| assert_eq!(id, 4))
            .expect("on screen");
        let mut closed = Vec::new();
        board.close_if_unchanged(&ended, |id| closed.push(id));
        assert_eq!(closed, [4]);
        // The card is gone: the next request in the group gets a new one.
        board.expect("next");
        assert_eq!(
            board.show(&notice("next", "source", 2), |replaces| {
                assert_eq!(replaces, 0);
                Some(5)
            }),
            Some(5)
        );
    }

    #[test]
    fn a_request_ended_before_its_notification_is_sent_is_never_shown() {
        let board = Board::default();
        board.expect("quick");
        assert!(board
            .end("quick", |_, _| panic!("nothing is on screen yet"))
            .is_none());
        assert_eq!(
            board.show(&notice("quick", "source", 1), |_| panic!("sent")),
            None
        );
        board.forget("quick");
        assert!(Board::lock(&board.live).is_empty());
    }

    #[test]
    fn a_decision_during_a_send_ends_what_the_send_put_up() {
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
            let end = scope.spawn(|| {
                board
                    .end("racing", |id, _| assert_eq!(id, 9))
                    .map(|ended| ended.id)
            });
            release.send(()).unwrap();
            assert_eq!(show.join().unwrap(), Some(9));
            assert_eq!(end.join().unwrap(), Some(9));
        });
    }
}
