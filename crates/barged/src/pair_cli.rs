//! `barged pair`: decide pairing requests on the machine being paired.
//!
//! On its own it asks about whatever is waiting, and waits if nothing is yet,
//! so pairing can be started on either machine first. `--approve` and its
//! `--deny`, `--yes` and `--request` flags are the scripted forms. Nothing is
//! ever approved by default.

use std::io::{self, BufRead, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use barge_machine::{DaemonClient, PendingPairRequest};
use barged::{Config, Error, Result, Serving};

use crate::{resolve_local_config, USAGE};

/// How often a waiting `barged pair` asks the daemon again.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The control socket the Linux install guide configures for a managed host.
/// When no config is found, a desktop owner in the socket group can try this
/// path: the daemon still admits only its own account and configured owner by
/// uid.
const MANAGED_LINUX_SOCKET: &str = "/run/barge-control/control.sock";

#[derive(Debug, Default)]
struct Options {
    config: Option<PathBuf>,
    socket: Option<PathBuf>,
    approve: bool,
    deny: bool,
    yes: bool,
    request_id: Option<String>,
}

/// What the operator is being asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Bare `barged pair`: approve, deny, or leave it waiting.
    Ask,
    /// `--approve`: approve or leave it waiting.
    Approve,
    /// `--approve --deny`: deny or leave it waiting.
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    Approve,
    Deny,
}

pub(crate) fn run(arguments: &[String]) -> Result<()> {
    if arguments
        .iter()
        .any(|argument| argument == "--help" || argument == "-h")
    {
        println!("{USAGE}");
        return Ok(());
    }
    let options = parse(arguments)?;
    let mode = match (options.approve, options.deny) {
        (false, _) => Mode::Ask,
        (true, false) => Mode::Approve,
        (true, true) => Mode::Deny,
    };
    let client = DaemonClient::control(control_socket(&options)?);
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    let requests = if mode == Mode::Ask {
        let (requests, waited) = wait_for_requests(&client, &mut output, || {
            std::thread::sleep(POLL_INTERVAL);
        })?;
        if waited {
            discard_typeahead();
        }
        requests
    } else {
        pending(&client)?
    };
    decide(&client, &requests, mode, &options, &mut input, &mut output)
}

fn parse(arguments: &[String]) -> Result<Options> {
    let mut options = Options::default();
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        let mut value = |what: &str| {
            rest.next()
                .ok_or_else(|| Error::new(format!("{argument} needs {what}")))
        };
        match argument.as_str() {
            "--approve" => options.approve = true,
            "--deny" => options.deny = true,
            "--yes" => options.yes = true,
            "--config" => options.config = Some(PathBuf::from(value("a path")?)),
            "--socket" => options.socket = Some(PathBuf::from(value("a path")?)),
            "--request" => options.request_id = Some(value("a request ID")?.clone()),
            other => {
                return Err(Error::new(format!(
                    "unknown pair option {other:?}\n\n{USAGE}"
                )));
            }
        }
    }
    // These script a decision, which a bare `pair` must never make unasked.
    if !options.approve && (options.deny || options.yes || options.request_id.is_some()) {
        return Err(Error::new(
            "--deny, --yes and --request need --approve; run `barged pair` on its own to be asked",
        ));
    }
    Ok(options)
}

/// `--socket` as given, else the control socket the resolved config names.
fn control_socket(options: &Options) -> Result<PathBuf> {
    if let Some(socket) = &options.socket {
        return Ok(socket.clone());
    }
    let managed = cfg!(target_os = "linux").then(|| Path::new(MANAGED_LINUX_SOCKET));
    control_socket_with(
        options,
        resolve_local_config(options.config.clone()),
        managed,
    )
}

/// Resolve the config unless the operator gave `--socket`. When no config was
/// found, a managed Linux socket that already exists can stand in for it; the
/// daemon checks the caller's uid before doing anything.
fn control_socket_with(
    options: &Options,
    resolved: Result<PathBuf>,
    managed: Option<&Path>,
) -> Result<PathBuf> {
    let config_path = match resolved {
        Ok(path) => path,
        Err(error) => {
            if options.config.is_none() {
                if let Some(socket) = managed.filter(|path| is_socket(path)) {
                    return Ok(socket.to_path_buf());
                }
            }
            return Err(error);
        }
    };
    let config = Config::load(&config_path)?;
    if config.serving() == Serving::Tailnet {
        return Err(Error::new(
            "pair requires a LAN address: set mode to lan, or add a tailscale block beside a LAN listen",
        ));
    }
    Ok(config.control_socket())
}

fn is_socket(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_socket())
}

fn pending(client: &DaemonClient) -> Result<Vec<PendingPairRequest>> {
    client
        .pending_pairs()
        .map(|list| list.requests)
        .map_err(|e| Error::new(e.message()))
}

/// The pending requests, waiting for the first if there is none, with whether
/// it had to wait. `pause` runs between looks.
fn wait_for_requests(
    client: &DaemonClient,
    output: &mut impl Write,
    mut pause: impl FnMut(),
) -> Result<(Vec<PendingPairRequest>, bool)> {
    let mut waited = false;
    loop {
        let requests = pending(client)?;
        if !requests.is_empty() {
            return Ok((requests, waited));
        }
        if !waited {
            say(
                output,
                "No pairing request is waiting. Start one on the other device: \
                 `barge machine pair`, or Add in the Barge app.\n\
                 Waiting for it; press Ctrl-C to stop.",
            )?;
            waited = true;
        }
        pause();
    }
}

/// Drop what was typed while waiting, so a stray `y` cannot decide a request
/// the operator has not seen yet.
fn discard_typeahead() {
    // SAFETY: `tcflush` only discards queued terminal input; on anything but a
    // terminal it fails and changes nothing.
    unsafe {
        libc::tcflush(libc::STDIN_FILENO, libc::TCIFLUSH);
    }
}

/// List `requests`, settle on one and a verdict, and send it.
fn decide(
    client: &DaemonClient,
    requests: &[PendingPairRequest],
    mode: Mode,
    options: &Options,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    let wanted = options.request_id.as_deref();
    if requests.is_empty() {
        return match wanted {
            Some(id) => Err(no_such_request(id)),
            None => say(output, "no pending pairing requests"),
        };
    }
    for (index, item) in requests.iter().enumerate() {
        say(
            output,
            &format!(
                "[{}] {}  code: {}  id: {}",
                index + 1,
                item.client_name,
                item.code,
                item.request_id
            ),
        )?;
    }

    let scripted = if mode == Mode::Deny {
        Verdict::Deny
    } else {
        Verdict::Approve
    };
    let (chosen, verdict) = match (wanted, requests) {
        (Some(id), _) => {
            let chosen = requests
                .iter()
                .find(|item| item.request_id == id)
                .ok_or_else(|| no_such_request(id))?;
            (chosen, scripted)
        }
        (None, [only]) if options.yes => (only, scripted),
        (None, [only]) => (only, prompt_one(only, mode, input, output)?),
        (None, several) => prompt_choice(several, mode, input, output)?,
    };

    match verdict {
        Verdict::Deny => {
            client
                .deny_pair(&chosen.request_id)
                .map_err(|e| Error::new(e.message()))?;
            say(
                output,
                &format!("denied {} ({})", chosen.client_name, chosen.request_id),
            )
        }
        Verdict::Approve => {
            let approved = client
                .approve_pair(&chosen.request_id)
                .map_err(|e| Error::new(e.message()))?;
            say(
                output,
                &format!(
                    "approved {} (client id {})",
                    approved.client.name, approved.client.id
                ),
            )
        }
    }
}

/// Write one line and flush it, so it shows before a wait or a prompt.
fn say(output: &mut impl Write, line: &str) -> Result<()> {
    writeln!(output, "{line}")
        .and_then(|()| output.flush())
        .map_err(|e| Error::new(format!("cannot write output: {e}")))
}

fn no_such_request(id: &str) -> Error {
    Error::new(format!("no pending pairing request {id:?}"))
}

fn cancelled() -> Error {
    Error::new("pairing approval cancelled")
}

/// Write `prompt` and read one trimmed, non-empty answer. An empty line or the
/// end of input cancels.
fn read_answer(input: &mut impl BufRead, output: &mut impl Write, prompt: &str) -> Result<String> {
    write!(output, "{prompt}")
        .and_then(|()| output.flush())
        .map_err(|e| Error::new(format!("cannot write prompt: {e}")))?;
    let mut line = String::new();
    input
        .read_line(&mut line)
        .map_err(|e| Error::new(format!("cannot read answer: {e}")))?;
    match line.trim() {
        "" => Err(cancelled()),
        answer => Ok(answer.to_owned()),
    }
}

/// Parse a yes/no answer: `y`/`yes` and `n`/`no`, case-insensitively.
fn parse_yes_no(answer: &str) -> Option<bool> {
    match answer.to_ascii_lowercase().as_str() {
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    }
}

/// Ask about one request until the operator answers yes or no, types its code,
/// or cancels. Anything else asks again.
fn prompt_one(
    request: &PendingPairRequest,
    mode: Mode,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<Verdict> {
    let PendingPairRequest {
        client_name: name,
        code,
        ..
    } = request;
    let prompt = match mode {
        Mode::Ask => format!(
            "Approve {name}? Only if {name} shows the code {code}. \
             [y = approve, n = deny, Enter = decide later]: "
        ),
        Mode::Approve => format!(
            "Approve pairing with {name} (code {code}) only if this code matches the code \
             shown on {name}? [y/N]: "
        ),
        Mode::Deny => format!("Deny pairing with {name} (code {code})? [y/N]: "),
    };
    loop {
        let answer = read_answer(input, output, &prompt)?;
        match (parse_yes_no(&answer), mode) {
            (Some(true), Mode::Deny) => return Ok(Verdict::Deny),
            (Some(true), _) => return Ok(Verdict::Approve),
            (Some(false), Mode::Ask) => return Ok(Verdict::Deny),
            (Some(false), _) => return Err(cancelled()),
            (None, Mode::Deny) if answer == *code => return Ok(Verdict::Deny),
            (None, _) if answer == *code => return Ok(Verdict::Approve),
            (None, _) => say(output, "please answer y or n, or type the matching code")?,
        }
    }
}

/// Ask which of several requests to decide, until the operator picks one or
/// cancels. An unrecognised answer asks again.
fn prompt_choice<'a>(
    requests: &'a [PendingPairRequest],
    mode: Mode,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<(&'a PendingPairRequest, Verdict)> {
    let count = requests.len();
    let prompt = match mode {
        Mode::Ask => format!(
            "Type the code the other device shows to approve it, or 1-{count} to decide one \
             [Enter = decide later]: "
        ),
        Mode::Approve => {
            format!("Approve request [1-{count} or request ID or code, empty to cancel]: ")
        }
        Mode::Deny => format!("Deny request [1-{count} or request ID or code, empty to cancel]: "),
    };
    loop {
        let answer = read_answer(input, output, &prompt)?;
        let Some(chosen) = choose_request(requests, &answer) else {
            say(
                output,
                &format!("unrecognised answer {answer:?}; enter a list number, request ID or code"),
            )?;
            continue;
        };
        let verdict = match mode {
            Mode::Approve => Verdict::Approve,
            Mode::Deny => Verdict::Deny,
            // Typing the matching code is the check itself; a number or ID
            // still needs it.
            Mode::Ask if answer == chosen.code => Verdict::Approve,
            Mode::Ask => prompt_one(chosen, mode, input, output)?,
        };
        return Ok((chosen, verdict));
    }
}

/// The request an answer selects: the one whose code it is, then by request ID,
/// then by 1-based list number.
fn choose_request<'a>(
    requests: &'a [PendingPairRequest],
    answer: &str,
) -> Option<&'a PendingPairRequest> {
    let mut coded = requests.iter().filter(|item| item.code == answer);
    if let (Some(only), None) = (coded.next(), coded.next()) {
        return Some(only);
    }
    requests
        .iter()
        .find(|item| item.request_id == answer)
        .or_else(|| requests.get(answer.parse::<usize>().ok()?.checked_sub(1)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use barge_machine::{KeyPair, PairRole, PairStatus};
    use barged::{Daemon, PowerController, SystemClock};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn choose_request_accepts_code_id_and_number_only() {
        let pending = |id: &str, code: &str| PendingPairRequest {
            request_id: id.to_string(),
            client_name: "client".to_string(),
            code: code.to_string(),
            created_at_unix_ms: 0,
            expires_at_unix_ms: 0,
        };
        let requests = vec![pending("aaa", "111111"), pending("bbb", "222222")];
        let chosen = |answer: &str| {
            choose_request(&requests, answer).map(|request| request.request_id.as_str())
        };
        assert_eq!(
            chosen("222222"),
            Some("bbb"),
            "an exact code selects its request"
        );
        assert_eq!(chosen("aaa"), Some("aaa"), "the request ID selects it");
        assert_eq!(chosen("2"), Some("bbb"), "the list number selects it");
        assert_eq!(chosen("999999"), None, "a mismatched code selects nothing");
        assert_eq!(chosen("3"), None, "an out-of-range number selects nothing");
        assert_eq!(chosen("0"), None);
        assert_eq!(chosen("nonsense"), None);
        assert_eq!(chosen(""), None);

        let shared = vec![pending("aaa", "111111"), pending("bbb", "111111")];
        assert_eq!(
            choose_request(&shared, "111111"),
            None,
            "a code two requests share picks neither"
        );
    }

    #[test]
    fn yes_no_answers_are_case_insensitive_and_narrow() {
        for answer in ["y", "Y", "yes", "YES", "Yes"] {
            assert_eq!(parse_yes_no(answer), Some(true), "{answer:?}");
        }
        for answer in ["n", "N", "no", "NO"] {
            assert_eq!(parse_yes_no(answer), Some(false), "{answer:?}");
        }
        for answer in ["", "maybe", "1", "123456"] {
            assert_eq!(parse_yes_no(answer), None, "{answer:?}");
        }
    }

    #[test]
    fn a_missing_config_falls_back_to_an_existing_managed_socket_only() {
        let temp = barge::testing::TempDir::new("barged-pair-socket").unwrap();
        let alias = temp.short_alias().unwrap();
        let managed = alias.child("managed.sock");
        let listener = std::os::unix::net::UnixListener::bind(&managed).unwrap();
        let missing = || Error::new("no config found; tried /nonexistent");
        let options = Options::default();

        assert_eq!(
            control_socket_with(&options, Err(missing()), Some(&managed)).unwrap(),
            managed,
            "the documented managed socket stands in when no config exists"
        );
        assert!(
            control_socket_with(&options, Err(missing()), Some(&alias.child("none.sock")))
                .unwrap_err()
                .to_string()
                .contains("no config found"),
            "a missing managed socket keeps the config error"
        );
        let regular = alias.child("not-a-socket");
        std::fs::write(&regular, "not a socket").unwrap();
        assert!(
            control_socket_with(&options, Err(missing()), Some(&regular)).is_err(),
            "a regular file at the managed path is not tried"
        );

        let explicit = Options {
            config: Some(alias.child("explicit.json")),
            ..Options::default()
        };
        assert!(
            control_socket_with(&explicit, Err(missing()), Some(&managed)).is_err(),
            "an explicit --config never falls back to the managed socket"
        );

        let config_path = alias.child("config.json");
        let configured = alias.child("configured.sock");
        std::fs::write(
            &config_path,
            format!(
                r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{},"control":{{"socket":{}}}}}"#,
                serde_json::to_string(&alias.child("state")).unwrap(),
                serde_json::to_string(&configured).unwrap()
            ),
        )
        .unwrap();
        assert_eq!(
            control_socket_with(&options, Ok(config_path), Some(&managed)).unwrap(),
            configured,
            "a resolved config keeps naming its own socket"
        );
        drop(listener);
    }

    #[test]
    fn scripted_flags_need_approve() {
        let parse_of = |arguments: &[&str]| {
            parse(
                &arguments
                    .iter()
                    .map(|a| (*a).to_string())
                    .collect::<Vec<_>>(),
            )
        };
        for arguments in [&["--deny"][..], &["--yes"], &["--request", "id"]] {
            let error = parse_of(arguments).unwrap_err().to_string();
            assert!(error.contains("need --approve"), "{arguments:?}: {error}");
        }
        assert!(parse_of(&[]).is_ok());
        assert!(parse_of(&["--config", "c", "--socket", "s"]).is_ok());
        assert!(parse_of(&["--approve", "--deny", "--yes", "--request", "id"]).is_ok());
        assert!(parse_of(&["--request"]).is_err());
    }

    /// A daemon on loopback with a control socket.
    struct PairHarness {
        _temp: barge::testing::TempDir,
        _alias: barge::testing::ShortAlias,
        client: DaemonClient,
        local: DaemonClient,
        running: Arc<AtomicBool>,
        server: Option<thread::JoinHandle<()>>,
    }

    impl PairHarness {
        fn start() -> Self {
            let temp = barge::testing::TempDir::new("barged-cli-approve").unwrap();
            let alias = temp.short_alias().unwrap();
            let config = Config::parse(
                format!(
                    r#"{{"listen":"127.0.0.1:0","mode":"lan","state_dir":{},"control":{{"socket":{}}}}}"#,
                    serde_json::to_string(temp.path()).unwrap(),
                    serde_json::to_string(&alias.child("c.sock")).unwrap()
                )
                .as_bytes(),
            )
            .unwrap();
            let clock = Arc::new(SystemClock);
            let controller = PowerController::new(Arc::new(crate::platform_power()), clock.clone());
            let daemon = Arc::new(
                Daemon::new(
                    &config,
                    controller,
                    Arc::new(barged::TailscaleLookup::new("/nonexistent")),
                    clock,
                )
                .unwrap(),
            );
            let listener = daemon.bind().unwrap();
            let addr = listener.local_addr().unwrap();
            let running = Arc::new(AtomicBool::new(true));
            let flag = running.clone();
            let server = thread::spawn(move || daemon.serve(listener, &flag).unwrap());
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !config.control_socket().exists() {
                assert!(std::time::Instant::now() < deadline, "no control socket");
                thread::sleep(Duration::from_millis(10));
            }
            Self {
                client: DaemonClient::at(format!("http://{addr}")),
                local: DaemonClient::control(config.control_socket()),
                running,
                server: Some(server),
                _temp: temp,
                _alias: alias,
            }
        }

        /// Start a pairing from a fresh client; returns its request ID and
        /// the code both sides derive.
        fn start_pair(&self, name: &str) -> (String, String) {
            let keys = KeyPair::generate().unwrap();
            let started = self
                .client
                .start_pair(name, &keys.public_key_hex())
                .unwrap();
            let peer_pub = barge_machine::parse_public_key(&started.public_key).unwrap();
            let code = keys
                .derive(&peer_pub, PairRole::Client)
                .unwrap()
                .code()
                .to_string();
            (started.request_id, code)
        }

        fn status(&self, request_id: &str) -> PairStatus {
            self.client.pair_status(request_id).unwrap().status
        }

        /// Decide what is pending, with `answer` as the whole typed input.
        fn answer(&self, mode: Mode, answer: &str) -> (Result<()>, String) {
            let mut output = Vec::new();
            let mut input = Cursor::new(answer.as_bytes().to_vec());
            let requests = pending(&self.local).unwrap();
            let result = decide(
                &self.local,
                &requests,
                mode,
                &Options::default(),
                &mut input,
                &mut output,
            );
            (result, String::from_utf8(output).unwrap())
        }
    }

    impl Drop for PairHarness {
        fn drop(&mut self) {
            self.running.store(false, Ordering::SeqCst);
            if let Some(server) = self.server.take() {
                let _ = server.join();
            }
        }
    }

    fn wrong_code(code: &str) -> String {
        if code == "000000" {
            "111111".to_string()
        } else {
            "000000".to_string()
        }
    }

    #[test]
    fn bare_pair_started_after_the_request_shows_it_without_waiting() {
        let harness = PairHarness::start();
        let (request_id, _code) = harness.start_pair("MacBook");
        let mut output = Vec::new();

        let (requests, waited) = wait_for_requests(&harness.local, &mut output, || {
            panic!("nothing to wait for")
        })
        .unwrap();

        assert!(!waited);
        assert!(output.is_empty());
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].request_id, request_id);
    }

    #[test]
    fn bare_pair_started_first_says_it_is_waiting_and_picks_up_the_request() {
        let harness = PairHarness::start();
        let mut output = Vec::new();
        let mut looks = 0;
        let mut request = None;

        // The request arrives during the second wait, as if started later.
        let (requests, waited) = wait_for_requests(&harness.local, &mut output, || {
            looks += 1;
            if looks == 2 {
                request = Some(harness.start_pair("MacBook"));
            }
        })
        .unwrap();

        let (request_id, _code) = request.expect("started while waiting");
        assert!(waited);
        assert_eq!(looks, 2);
        assert_eq!(requests[0].request_id, request_id);
        let text = String::from_utf8(output).unwrap();
        assert_eq!(
            text.matches("No pairing request is waiting").count(),
            1,
            "{text}"
        );
        assert!(text.contains("barge machine pair"), "{text}");
        assert!(text.contains("Ctrl-C"), "{text}");
    }

    #[test]
    fn bare_pair_yes_approves_and_no_denies() {
        let harness = PairHarness::start();
        let (request_id, code) = harness.start_pair("MacBook");
        let (result, text) = harness.answer(Mode::Ask, "y\n");
        result.unwrap();
        assert!(
            text.contains(&format!("Only if MacBook shows the code {code}.")),
            "{text}"
        );
        assert!(text.contains("approved MacBook"), "{text}");
        assert_eq!(harness.status(&request_id), PairStatus::Approved);

        let (request_id, _code) = harness.start_pair("Stranger");
        let (result, text) = harness.answer(Mode::Ask, "n\n");
        result.unwrap();
        assert!(text.contains("denied Stranger"), "{text}");
        assert_eq!(harness.status(&request_id), PairStatus::Denied);
    }

    #[test]
    fn empty_input_and_end_of_input_decide_nothing_in_any_mode() {
        let harness = PairHarness::start();
        let (request_id, _code) = harness.start_pair("MacBook");

        for mode in [Mode::Ask, Mode::Approve, Mode::Deny] {
            for answer in ["\n", ""] {
                let (result, _text) = harness.answer(mode, answer);
                let error = result.unwrap_err();
                assert!(error.to_string().contains("cancelled"), "{error}");
                assert_eq!(
                    harness.status(&request_id),
                    PairStatus::Pending,
                    "{mode:?} {answer:?} must not decide the request"
                );
            }
        }
        let (result, _text) = harness.answer(Mode::Approve, "n\n");
        assert!(result.is_err());
        assert_eq!(harness.status(&request_id), PairStatus::Pending);
    }

    #[test]
    fn garbage_and_a_wrong_code_ask_again_and_the_matching_code_approves() {
        let harness = PairHarness::start();
        let (request_id, code) = harness.start_pair("MacBook");

        for mode in [Mode::Ask, Mode::Approve] {
            let (result, text) = harness.answer(mode, &format!("maybe\n{}\n", wrong_code(&code)));
            assert!(result.is_err(), "{text}");
            assert_eq!(text.matches("please answer y or n").count(), 2, "{text}");
            assert_eq!(
                harness.status(&request_id),
                PairStatus::Pending,
                "a mismatched code must not approve"
            );
        }

        let (result, _text) = harness.answer(Mode::Ask, &format!("maybe\n{code}\n"));
        result.unwrap();
        assert_eq!(harness.status(&request_id), PairStatus::Approved);
    }

    #[test]
    fn approve_and_deny_flags_take_a_yes() {
        let harness = PairHarness::start();
        let (approved, _code) = harness.start_pair("MacBook");
        let (result, text) = harness.answer(Mode::Approve, "yes\n");
        result.unwrap();
        assert!(
            text.contains("only if this code matches the code shown on MacBook"),
            "{text}"
        );
        assert_eq!(harness.status(&approved), PairStatus::Approved);

        let (denied, _code) = harness.start_pair("MacBook");
        let (result, _text) = harness.answer(Mode::Deny, "y\n");
        result.unwrap();
        assert_eq!(harness.status(&denied), PairStatus::Denied);
    }

    #[test]
    fn several_requests_are_chosen_by_code_or_by_number_then_confirmed() {
        let harness = PairHarness::start();
        let (first_id, _first_code) = harness.start_pair("Alpha");
        let (second_id, second_code) = harness.start_pair("Beta");

        // Garbage asks again; the typed code then approves its request.
        let (result, text) = harness.answer(Mode::Ask, &format!("nonsense\n{second_code}\n"));
        result.unwrap();
        assert!(text.contains("unrecognised answer"), "{text}");
        assert_eq!(harness.status(&second_id), PairStatus::Approved);
        assert_eq!(
            harness.status(&first_id),
            PairStatus::Pending,
            "only the coded request is decided"
        );

        let (third_id, _third_code) = harness.start_pair("Gamma");
        // A list number alone decides nothing; its yes/no question does.
        let (result, _text) = harness.answer(Mode::Ask, "2\n\n");
        assert!(result.is_err());
        assert_eq!(harness.status(&third_id), PairStatus::Pending);

        let (result, text) = harness.answer(Mode::Ask, "2\nn\n");
        result.unwrap();
        assert!(text.contains("Approve Gamma?"), "{text}");
        assert_eq!(harness.status(&third_id), PairStatus::Denied);
        assert_eq!(harness.status(&first_id), PairStatus::Pending);
    }

    #[test]
    fn several_requests_under_approve_take_a_number_directly() {
        let harness = PairHarness::start();
        let (first_id, _code) = harness.start_pair("Alpha");
        let (second_id, _code) = harness.start_pair("Beta");

        let (result, _text) = harness.answer(Mode::Approve, "2\n");
        result.unwrap();

        assert_eq!(harness.status(&second_id), PairStatus::Approved);
        assert_eq!(harness.status(&first_id), PairStatus::Pending);
    }
}
