//! Service account identity and the workstation login environment.

use std::collections::BTreeMap;
use std::ffi::{CStr, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use barge::run::{RunMode, RunOutcome};
use barge_machine::RunOutputStream;

use super::{exec, git_credentials::current_euid, lock, HostEnv};
use crate::{Error, Result};

const LOGIN_REFRESH: Duration = Duration::from_secs(60);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(5);
const LOGIN_CAPTURE_RETRIES: usize = 1;
const LOGIN_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_LOGIN_OUTPUT: usize = 1 << 20;
const SYSTEM_PATH: &str = "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

/// The daemon's effective account is authoritative, even when the launcher
/// supplied a different HOME or USER.
pub(super) fn service_environment() -> Result<(HostEnv, String)> {
    let uid = current_euid();
    if uid == 0 {
        return Err(Error::new(
            "remote runs require barged to run as an unprivileged account",
        ));
    }
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut buf = vec![0; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: The record, result pointer and backing buffer are writable for
    // the duration of the lookup. The returned strings are read before buf drops.
    let status = unsafe {
        libc::getpwuid_r(
            uid,
            pwd.as_mut_ptr(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut found,
        )
    };
    if status != 0 {
        return Err(Error::new(format!(
            "cannot look up barged account (uid {uid}): {}",
            std::io::Error::from_raw_os_error(status)
        )));
    }
    if found.is_null() {
        return Err(Error::new(format!("no barged account for uid {uid}")));
    }
    // SAFETY: A successful lookup with a non-null result initialized pwd.
    let pwd = unsafe { pwd.assume_init() };
    if pwd.pw_dir.is_null() || pwd.pw_name.is_null() {
        return Err(Error::new(format!(
            "barged account {uid} has no home or name"
        )));
    }
    // SAFETY: The non-null fields point to NUL-terminated strings in buf.
    let (home, user, shell) = unsafe {
        (
            PathBuf::from(OsStr::from_bytes(CStr::from_ptr(pwd.pw_dir).to_bytes())),
            CStr::from_ptr(pwd.pw_name).to_string_lossy().into_owned(),
            if pwd.pw_shell.is_null() {
                String::new()
            } else {
                CStr::from_ptr(pwd.pw_shell).to_string_lossy().into_owned()
            },
        )
    };
    Ok((
        HostEnv {
            home,
            path: SYSTEM_PATH.to_owned(),
            user,
            transient_units: cfg!(target_os = "linux"),
        },
        shell,
    ))
}

type Variables = BTreeMap<String, String>;

#[derive(Default)]
pub(super) struct LoginEnvironment {
    shell: String,
    captured: Mutex<Option<(Instant, Variables)>>,
}

impl LoginEnvironment {
    pub(super) fn for_shell(shell: String) -> Self {
        Self {
            shell,
            ..Self::default()
        }
    }

    pub(super) fn snapshot(&self, mode: RunMode, host: &HostEnv) -> Result<Variables> {
        self.snapshot_with(mode, || capture_login(&self.shell, host))
    }

    pub(super) fn snapshot_with(
        &self,
        mode: RunMode,
        capture: impl FnMut() -> Result<Variables>,
    ) -> Result<Variables> {
        if mode == RunMode::Managed {
            return Ok(Variables::new());
        }
        let mut captured = lock(&self.captured);
        if let Some((expires, values)) = captured.as_ref() {
            if Instant::now() < *expires {
                return Ok(values.clone());
            }
        }
        let values = capture_with_retry(capture)?;
        *captured = Some((Instant::now() + LOGIN_REFRESH, values.clone()));
        Ok(values)
    }
}

fn capture_with_retry(mut capture: impl FnMut() -> Result<Variables>) -> Result<Variables> {
    let mut last_error = None;
    for attempt in 0..=LOGIN_CAPTURE_RETRIES {
        match capture() {
            Ok(values) => return Ok(values),
            Err(error) => {
                last_error = Some(error);
                if attempt < LOGIN_CAPTURE_RETRIES {
                    std::thread::sleep(LOGIN_RETRY_DELAY);
                }
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| Error::new("workstation login environment capture was not attempted")))
}

fn capture_login(account_shell: &str, host: &HostEnv) -> Result<Variables> {
    let shell = std::env::var("SHELL")
        .ok()
        .filter(|shell| !shell.is_empty())
        .unwrap_or_else(|| {
            if account_shell.is_empty() {
                "/bin/sh"
            } else {
                account_shell
            }
            .to_owned()
        });
    let mut seed: Variables = std::env::vars_os()
        .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?)))
        .collect();
    seed.insert("HOME".to_owned(), host.home.to_string_lossy().into_owned());
    seed.insert("USER".to_owned(), host.user.clone());
    let ssh_socket = seed
        .get("SSH_AUTH_SOCK")
        .filter(|value| !value.is_empty())
        .cloned();
    let stdout = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&stdout);
    let outcome = exec::run_command(
        &host.home,
        &[
            shell,
            "-lc".to_owned(),
            "printf '\\000'; exec /usr/bin/env -0".to_owned(),
        ],
        &seed,
        LOGIN_TIMEOUT,
        &Arc::new(AtomicBool::new(false)),
        None,
        move |stream, bytes| {
            if stream == RunOutputStream::Stdout {
                let mut output = lock(&capture);
                if output.len() <= MAX_LOGIN_OUTPUT {
                    output.extend(bytes);
                }
            }
        },
    );
    let stdout = lock(&stdout);
    if outcome != (RunOutcome::Exited { code: 0 }) || stdout.len() > MAX_LOGIN_OUTPUT {
        return Err(Error::new(
            "cannot capture workstation login environment; check the owner's login shell",
        ));
    }
    let mut values = parse_login_output(&stdout)?;
    if let Some(socket) = ssh_socket {
        values.entry("SSH_AUTH_SOCK".to_owned()).or_insert(socket);
    }
    Ok(values)
}

fn parse_login_output(stdout: &[u8]) -> Result<Variables> {
    // The marker separates shell startup chatter from NUL-delimited entries.
    let marker = stdout
        .iter()
        .position(|&byte| byte == 0)
        .ok_or_else(|| Error::new("workstation login shell did not print its environment"))?;
    Ok(stdout[marker + 1..]
        .split(|&byte| byte == 0)
        .filter_map(|entry| {
            let (key, value) = std::str::from_utf8(entry).ok()?.split_once('=')?;
            (!matches!(key, "" | "_" | "PWD" | "OLDPWD" | "SHLVL"))
                .then(|| (key.to_owned(), value.to_owned()))
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workstation_captures_and_caches_login_environment() {
        let login = LoginEnvironment::default();
        let values = login.snapshot_with(RunMode::Workstation, || {
            parse_login_output(b"welcome=from profile\n\0PATH=/opt/tools:/usr/bin\0SSH_AUTH_SOCK=/tmp/agent\0TOKEN=a=b\nline\0PWD=/home/user\0")
        }).unwrap();
        assert_eq!(
            values,
            BTreeMap::from([
                ("PATH".to_owned(), "/opt/tools:/usr/bin".to_owned()),
                ("SSH_AUTH_SOCK".to_owned(), "/tmp/agent".to_owned()),
                ("TOKEN".to_owned(), "a=b\nline".to_owned()),
            ])
        );
        assert_eq!(
            login
                .snapshot_with(RunMode::Workstation, || panic!("must use the snapshot"))
                .unwrap(),
            values
        );
        lock(&login.captured).as_mut().unwrap().0 = Instant::now();
        assert!(login
            .snapshot_with(RunMode::Workstation, || Ok(Variables::new()))
            .unwrap()
            .is_empty());
    }

    #[test]
    fn workstation_retries_a_transient_login_capture_failure() {
        let mut attempts = 0;
        let values = capture_with_retry(|| {
            attempts += 1;
            if attempts == 1 {
                Err(Error::new("temporary login-shell failure"))
            } else {
                Ok(BTreeMap::from([(
                    "PATH".to_owned(),
                    "/opt/tools:/usr/bin".to_owned(),
                )]))
            }
        })
        .unwrap();

        assert_eq!(attempts, 2);
        assert_eq!(values["PATH"], "/opt/tools:/usr/bin");
    }

    #[test]
    fn managed_never_captures_or_uses_login_environment() {
        let login = LoginEnvironment::default();
        login
            .snapshot_with(RunMode::Workstation, || {
                Ok(BTreeMap::from([(
                    "SSH_AUTH_SOCK".to_owned(),
                    "/tmp/owner-agent".to_owned(),
                )]))
            })
            .unwrap();
        assert!(login
            .snapshot_with(RunMode::Managed, || panic!("must not capture"))
            .unwrap()
            .is_empty());
    }
}
