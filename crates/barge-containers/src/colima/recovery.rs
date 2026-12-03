//! Explicit recovery and reset of a managed Colima profile.

use super::{Colima, ColimaAdviceMode, ColimaError};

#[cfg(any(target_os = "macos", test, feature = "testing"))]
use std::path::{self, Path};
#[cfg(any(target_os = "macos", test, feature = "testing"))]
use std::time::{Duration, Instant};

#[cfg(any(target_os = "macos", test, feature = "testing"))]
use super::cleanup::{self, Host};
#[cfg(any(target_os = "macos", test, feature = "testing"))]
use super::runtime::{run_capture_raw, CapturedCommandFailure, RawRunError};
#[cfg(any(target_os = "macos", test, feature = "testing"))]
use super::{colima_output_looks_like_runtime_state_loss, parse_colima_running};
#[cfg(any(target_os = "macos", test, feature = "testing"))]
use super::{
    colima_profile_force_stop_advice_for, non_empty, validate_profile_name, COLIMA_START_TIMEOUT,
};
#[cfg(any(target_os = "macos", test, feature = "testing"))]
use crate::Error;

/// A phase reported just before an explicit Colima recovery or reset enters it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ColimaRecoveryPhase {
    /// Graceful `colima stop` for the profile.
    Stopping,
    /// Inspect the profile's pidfiles and terminate verified leftover hostagents.
    TerminatingProcesses,
    /// Probe Colima's status after cleanup.
    VerifyingStopped,
    /// Prepare the profile directories and managed configuration.
    Configuring,
    /// Start the profile with its managed configuration.
    Restarting,
    /// Verify that Colima reports the restarted profile is running.
    VerifyingHealth,
}

/// Receives each recovery or reset phase as it starts, including retry phases.
pub type ColimaRecoveryProgress<'a> = &'a mut dyn FnMut(ColimaRecoveryPhase);

/// The managed profile and completed steps of a successful recovery or reset.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ColimaRecoveryReport {
    /// Name of the profile on which the operation ran.
    pub profile: String,
    /// Ordered progress messages with subprocess output omitted.
    pub steps: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Action {
    Recover,
    Reset,
}

impl Colima {
    /// Explicitly stop, clean up, and restart a managed profile. A restart
    /// reporting an empty runtime receives one deeper repair pass. If a
    /// lifecycle lock directory is set, the exclusive lock covers all phases.
    /// This operation can stop every workload on the profile. macOS only.
    ///
    /// # Errors
    /// Refuses an unmanaged profile, a busy lifecycle lock, an unverified
    /// hostagent, or an unsuccessful repair or restart.
    pub fn recover_profile(
        &self,
        profile: &str,
        advice_mode: ColimaAdviceMode,
        progress: ColimaRecoveryProgress<'_>,
    ) -> Result<ColimaRecoveryReport, ColimaError> {
        self.recover_or_reset_profile(profile, Action::Recover, advice_mode, progress)
    }

    /// Explicitly stop and clean up a managed profile, requiring positive
    /// stopped status. If a lifecycle lock directory is set, the exclusive
    /// lock covers all phases. This operation can stop every workload on the
    /// profile. macOS only.
    ///
    /// # Errors
    /// Refuses an unmanaged profile, a busy lifecycle lock, an unverified
    /// hostagent, or a stopped state that could not be verified.
    pub fn reset_profile(
        &self,
        profile: &str,
        advice_mode: ColimaAdviceMode,
        progress: ColimaRecoveryProgress<'_>,
    ) -> Result<ColimaRecoveryReport, ColimaError> {
        self.recover_or_reset_profile(profile, Action::Reset, advice_mode, progress)
    }

    #[cfg(not(any(target_os = "macos", test, feature = "testing")))]
    fn recover_or_reset_profile(
        &self,
        _profile: &str,
        _action: Action,
        _advice_mode: ColimaAdviceMode,
        _progress: ColimaRecoveryProgress<'_>,
    ) -> Result<ColimaRecoveryReport, ColimaError> {
        Err(ColimaError::UnsupportedPlatform {
            operation: "Colima profile recovery",
        })
    }

    #[cfg(any(target_os = "macos", test, feature = "testing"))]
    fn recover_or_reset_profile(
        &self,
        profile: &str,
        action: Action,
        advice_mode: ColimaAdviceMode,
        progress: ColimaRecoveryProgress<'_>,
    ) -> Result<ColimaRecoveryReport, ColimaError> {
        let operation = "Colima profile recovery";
        super::runtime::require_macos_host(self.host_os(), operation)?;
        validate_profile_name(profile)?;
        self.require_managed(profile, operation)?;
        let instance_name = lima_instance_name(profile)?;
        if action == Action::Reset || self.home().exists() {
            self.require_colima_home(operation)?;
        }
        let _lock = self.exclusive_profile_lock(profile, operation)?;
        let home = absolute_home(self.home())?;
        // Resolve both homes once so status, restart (with its neutral cwd)
        // and pidfile cleanup address the same instance throughout recovery.
        let lima_home = self
            .lima_home
            .clone()
            .or_else(|| non_empty(std::env::var_os("LIMA_HOME")).map(Into::into))
            .unwrap_or_else(|| home.join("_lima"));
        let lima_home = absolute_home(&lima_home)?;
        let instance = lima_home.join(instance_name);
        if !home.is_dir() {
            match std::fs::symlink_metadata(&instance) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(ColimaError::Refused {
                    operation,
                    message:
                        "Colima home is missing but the Lima instance exists or cannot be inspected"
                            .to_owned(),
                }),
            }
        }
        let mut colima = self.clone().with_lima_home(lima_home);
        colima.home = home;

        let mut steps = vec![match action {
            Action::Recover => format!("[check] recovering Colima profile `{profile}`"),
            Action::Reset => {
                format!("[check] resetting Colima profile `{profile}` to a fully stopped state")
            }
        }];
        if colima.home().is_dir() {
            colima.stop_and_clean(
                profile,
                &instance,
                action,
                advice_mode,
                progress,
                &mut steps,
            )?;
        }
        if action == Action::Recover {
            match colima.restart_and_verify(profile, progress, &mut steps) {
                Ok(()) => {}
                Err(RawRunError::Failed(failure))
                    if colima_output_looks_like_runtime_state_loss(
                        &failure.stdout,
                        &failure.stderr,
                    ) =>
                {
                    steps.push(format!("[warning] profile `{profile}` still reported an empty runtime after restart; retrying one deeper repair pass"));
                    colima.stop_and_clean(
                        profile,
                        &instance,
                        action,
                        advice_mode,
                        progress,
                        &mut steps,
                    )?;
                    colima
                        .restart_and_verify(profile, progress, &mut steps)
                        .map_err(RawRunError::into_public_error)?;
                }
                Err(error) => return Err(error.into_public_error()),
            }
        }
        Ok(ColimaRecoveryReport {
            profile: profile.to_owned(),
            steps,
        })
    }
}

#[cfg(any(target_os = "macos", test, feature = "testing"))]
impl Colima {
    fn stop_and_clean(
        &self,
        profile: &str,
        instance: &Path,
        action: Action,
        advice_mode: ColimaAdviceMode,
        progress: ColimaRecoveryProgress<'_>,
        steps: &mut Vec<String>,
    ) -> Result<(), ColimaError> {
        progress(ColimaRecoveryPhase::Stopping);
        let graceful_ok = match self.stop_for_repair(profile) {
            Ok(()) => {
                steps.push(format!("[ok] stopped Colima profile `{profile}`"));
                true
            }
            Err(error) => {
                steps.push(format!("[warning] graceful stop failed for profile `{profile}`; inspecting profile pidfiles\n{error}"));
                false
            }
        };

        progress(ColimaRecoveryPhase::TerminatingProcesses);
        let cleaned = cleanup::terminate(
            &mut Host,
            instance,
            profile,
            graceful_ok,
            advice_mode,
            self.caller_name(),
        )
        .map_err(|error| ColimaError::Refused {
            operation: "Colima profile pidfile cleanup",
            message: format!("{}\n{error}", steps.join("\n")),
        })?;
        steps.extend(cleaned);

        progress(ColimaRecoveryPhase::VerifyingStopped);
        let reason = match self.probe_after_stop(profile, None) {
            Ok(StopStatus::Stopped) => {
                steps.push(format!(
                    "[ok] verified Colima profile `{profile}` is fully stopped"
                ));
                return Ok(());
            }
            // An empty runtime is the failure recovery can repair after
            // pidfile cleanup. A reset must positively prove stopped status.
            Ok(StopStatus::EmptyRuntime) if action == Action::Recover => {
                steps.push(format!(
                    "[warning] Colima profile `{profile}` reported an empty runtime after cleanup"
                ));
                return Ok(());
            }
            Ok(StopStatus::EmptyRuntime) => {
                "profile status is unavailable (empty runtime)".to_owned()
            }
            Ok(StopStatus::Running) => "profile is still running".to_owned(),
            Err(error) => error.to_string(),
        };
        Err(ColimaError::Refused {
            operation: "colima status",
            message: format!(
                "{}\n{reason}; refusing to proceed. {}",
                steps.join("\n"),
                colima_profile_force_stop_advice_for(self.caller_name(), profile, advice_mode),
            ),
        })
    }

    fn stop_for_repair(&self, profile: &str) -> Result<(), ColimaError> {
        let error = match self.stop_profile_under_lock(profile) {
            Ok(_) => return Ok(()),
            Err(error @ ColimaError::Timeout { .. }) => error,
            Err(error) => return Err(error),
        };
        // A timed-out stop can have completed on the VM side. Give status a
        // short settle window before falling back to pidfile cleanup.
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            match self.probe_after_stop(profile, Some(deadline)) {
                Ok(StopStatus::Stopped | StopStatus::EmptyRuntime) => return Ok(()),
                Ok(StopStatus::Running) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(Duration::from_millis(250).min(remaining));
                }
                Err(ColimaError::Timeout { .. }) => break,
                Err(probe_error) => return Err(probe_error),
            }
        }
        Err(error)
    }

    fn probe_after_stop(
        &self,
        profile: &str,
        deadline: Option<Instant>,
    ) -> Result<StopStatus, ColimaError> {
        let output = self.colima_status_output(profile, deadline)?;
        classify_stop_status(
            output.status.success(),
            &String::from_utf8_lossy(&output.stdout),
            &String::from_utf8_lossy(&output.stderr),
        )
        .ok_or(ColimaError::Parse {
            operation: "colima status",
            detail: "Colima stop status is unproven",
        })
    }

    fn restart_and_verify(
        &self,
        profile: &str,
        progress: ColimaRecoveryProgress<'_>,
        steps: &mut Vec<String>,
    ) -> Result<(), RawRunError> {
        // Config preparation must finish before the owning caller shows start.
        progress(ColimaRecoveryPhase::Configuring);
        self.prepare(profile, None)
            .map_err(|error| RawRunError::Other(error.into()))?;
        progress(ColimaRecoveryPhase::Restarting);
        let spec = self.start_command(profile, None);
        run_capture_raw(
            self.colima_start_process(&spec),
            spec.label,
            COLIMA_START_TIMEOUT,
        )?;
        steps.push(format!("[ok] started Colima profile `{profile}`"));

        progress(ColimaRecoveryPhase::VerifyingHealth);
        let output = self
            .colima_status_output(profile, None)
            .map_err(RawRunError::Other)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        if classify_stop_status(output.status.success(), &stdout, &stderr)
            != Some(StopStatus::Running)
        {
            return Err(RawRunError::Failed(CapturedCommandFailure {
                operation: "colima status",
                code: output.status.code(),
                stdout: stdout.into_owned(),
                stderr: stderr.into_owned(),
            }));
        }
        steps.push(format!(
            "[ok] verified Colima profile `{profile}` is healthy"
        ));
        Ok(())
    }
}

#[cfg(any(target_os = "macos", test, feature = "testing"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopStatus {
    Running,
    Stopped,
    EmptyRuntime,
}

#[cfg(any(target_os = "macos", test, feature = "testing"))]
fn classify_stop_status(success: bool, stdout: &str, stderr: &str) -> Option<StopStatus> {
    if colima_output_looks_like_runtime_state_loss(stdout, stderr) {
        Some(StopStatus::EmptyRuntime)
    } else if success && parse_colima_running(stdout, stderr) {
        Some(StopStatus::Running)
    } else if [stdout, stderr]
        .iter()
        .any(|text| text.to_ascii_lowercase().contains("not running"))
    {
        Some(StopStatus::Stopped)
    } else {
        None
    }
}

#[cfg(any(target_os = "macos", test, feature = "testing"))]
fn lima_instance_name(profile: &str) -> Result<String, ColimaError> {
    // Colima normalizes these aliases before choosing the instance and
    // colima.yaml. Require its canonical name so the declared profile and
    // lifecycle lock refer to the same VM as the commands and pidfiles.
    if profile.is_empty()
        || profile == "colima"
        || profile.starts_with("colima-")
        || !profile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    {
        return Err(ColimaError::Refused {
            operation: "Colima profile recovery",
            message: "profile needs a canonical Colima name for exact Lima pidfile lookup"
                .to_owned(),
        });
    }
    if profile == "default" {
        Ok("colima".to_owned())
    } else {
        Ok(format!("colima-{profile}"))
    }
}

#[cfg(any(target_os = "macos", test, feature = "testing"))]
fn absolute_home(home: &Path) -> Result<std::path::PathBuf, ColimaError> {
    path::absolute(home).map_err(|source| {
        Error::Io {
            operation: "resolve Colima recovery home",
            source,
        }
        .into()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stopped_verification_distinguishes_empty_runtime_from_stopped_and_unknown() {
        assert_eq!(
            classify_stop_status(false, "", "colima is not running"),
            Some(StopStatus::Stopped)
        );
        assert_eq!(
            classify_stop_status(true, "colima is running", ""),
            Some(StopStatus::Running)
        );
        assert_eq!(
            classify_stop_status(false, "", "error retrieving current runtime: empty value"),
            Some(StopStatus::EmptyRuntime)
        );
        assert_eq!(classify_stop_status(false, "colima is running", ""), None);
        assert_eq!(classify_stop_status(true, "", ""), None);
        assert_eq!(classify_stop_status(false, "", "status unavailable"), None);
    }

    #[test]
    fn lima_instance_names_follow_colima_without_ambiguous_profile_aliases() {
        assert_eq!(lima_instance_name("dev").unwrap(), "colima-dev");
        assert_eq!(lima_instance_name("default").unwrap(), "colima");
        assert!(lima_instance_name("colima").is_err());
        assert!(lima_instance_name("colima-dev").is_err());
        assert!(lima_instance_name("../dev").is_err());
    }
}
