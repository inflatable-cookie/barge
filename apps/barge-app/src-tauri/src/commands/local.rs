//! Doctor's last result, Moonlight launch, and safe HTTPS URL opening.

use barge::{BindingState, DoctorReport, VolumeState};
use serde::Serialize;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DoctorFinding {
    pub kind: &'static str,
    pub target: String,
    pub summary: String,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DoctorObservation {
    pub findings: usize,
    pub observed_at_unix_ms: u64,
    pub items: Vec<DoctorFinding>,
}

#[derive(Default, Clone, Debug, Serialize)]
pub struct DoctorStatus {
    pub observation: Option<DoctorObservation>,
    pub error: Option<String>,
}

#[derive(Default, Debug)]
pub struct DoctorState(pub Arc<Mutex<DoctorStatus>>);

pub fn extract_findings(report: &DoctorReport) -> Vec<DoctorFinding> {
    let mut items = Vec::new();
    for volume in &report.volume_reports {
        match &volume.state {
            VolumeState::Absent => items.push(DoctorFinding {
                kind: "volume",
                target: volume.name.clone(),
                summary: "Volume is absent".into(),
                detail: Some(volume.mount.display().to_string()),
            }),
            VolumeState::Mismatch { registered, found } => items.push(DoctorFinding {
                kind: "volume",
                target: volume.name.clone(),
                summary: "Different volume at mount".into(),
                detail: Some(format!("Expected {registered}, found {found}")),
            }),
            VolumeState::Present => {
                if let Some(layout) = &volume.layout {
                    if !layout.agrees {
                        items.push(DoctorFinding {
                            kind: "volume",
                            target: volume.name.clone(),
                            summary: "Volume layout disagrees with account layout".into(),
                            detail: None,
                        });
                    }
                    for class in &layout.classes {
                        if !class.exists {
                            items.push(DoctorFinding {
                                kind: "volume",
                                target: volume.name.clone(),
                                summary: format!("Missing class folder for {:?}", class.class),
                                detail: Some(class.path.display().to_string()),
                            });
                        }
                    }
                }
            }
        }
    }
    for binding in &report.binding_reports {
        match &binding.state {
            BindingState::Ok | BindingState::IdentityChanged { .. } => {}
            BindingState::Drifted {
                observed,
                expected,
                reason,
            } => {
                let detail = match observed {
                    Some(path) => format!(
                        "{reason} (observed {}, expected {})",
                        path.display(),
                        expected.display()
                    ),
                    None => format!("{reason} (expected {})", expected.display()),
                };
                items.push(DoctorFinding {
                    kind: "binding",
                    target: binding.consumer.clone(),
                    summary: "Binding drifted".into(),
                    detail: Some(detail),
                });
            }
            BindingState::Stale { reason } => items.push(DoctorFinding {
                kind: "binding",
                target: binding.consumer.clone(),
                summary: "Workflow file is stale".into(),
                detail: Some(reason.clone()),
            }),
            BindingState::Missing => items.push(DoctorFinding {
                kind: "binding",
                target: binding.consumer.clone(),
                summary: "Binding target is missing".into(),
                detail: Some(binding.path.display().to_string()),
            }),
            BindingState::Unavailable { reason } => items.push(DoctorFinding {
                kind: "binding",
                target: binding.consumer.clone(),
                summary: "Binding is unavailable".into(),
                detail: Some(reason.clone()),
            }),
        }
    }
    for misplaced in &report.misplaced_areas {
        items.push(DoctorFinding {
            kind: "misplaced_area",
            target: misplaced.area.clone(),
            summary: "Area roots found outside recorded folder".into(),
            detail: Some(format!(
                "Recorded {}, found {}",
                misplaced.recorded.display(),
                misplaced.found.display()
            )),
        });
    }
    items
}

fn doctor_in(account: &barge::Barge) -> Result<DoctorObservation, String> {
    let report = account.doctor().map_err(|error| error.to_string())?;
    let observed_at_unix_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |value| value.as_millis().try_into().unwrap_or(u64::MAX));
    let items = extract_findings(&report);
    Ok(DoctorObservation {
        findings: report.problems(),
        observed_at_unix_ms,
        items,
    })
}

impl DoctorState {
    fn record(&self, result: Result<DoctorObservation, String>) -> Result<(), String> {
        let mut status = self.0.lock().map_err(|error| error.to_string())?;
        match result {
            Ok(observation) => {
                status.observation = Some(observation);
                status.error = None;
                Ok(())
            }
            Err(error) => {
                status.error = Some(error.clone());
                Err(error)
            }
        }
    }
    pub fn refresh_in(&self, account: &barge::Barge) -> Result<(), String> {
        self.record(doctor_in(account))
    }
}

#[tauri::command]
pub async fn doctor_status(doctor: tauri::State<'_, DoctorState>) -> Result<DoctorStatus, String> {
    let doctor = DoctorState(doctor.0.clone());
    super::blocking(move || {
        match barge::Barge::open_read_only() {
            Ok(account) => {
                let _ = doctor.refresh_in(&account);
            }
            Err(error) => {
                let _ = doctor.record(Err(error.to_string()));
            }
        }
        doctor
            .0
            .lock()
            .map(|status| status.clone())
            .map_err(|error| error.to_string())
    })
    .await
}

/// Opens Moonlight. The menu and the window both launch it through here.
pub fn launch_moonlight() -> Result<(), String> {
    let status = std::process::Command::new("open")
        .args(["-a", "Moonlight"])
        .status()
        .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err("Could not open Moonlight".into())
    }
}

#[tauri::command]
pub async fn open_moonlight() -> Result<(), String> {
    super::blocking(launch_moonlight).await
}

/// Validate an HTTPS route URL before passing it to the OS launcher.
pub fn validate_https_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err("Only https:// URLs can be opened".into());
    };
    if rest.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
    {
        return Err("URL contains invalid characters".into());
    }
    Ok(trimmed)
}

#[tauri::command]
pub async fn open_url(url: String) -> Result<(), String> {
    let validated = validate_https_url(&url)?.to_owned();
    super::blocking(move || {
        #[cfg(target_os = "macos")]
        let status = std::process::Command::new("open")
            .arg(&validated)
            .status()
            .map_err(|error| error.to_string())?;
        #[cfg(not(target_os = "macos"))]
        let status = std::process::Command::new("xdg-open")
            .arg(&validated)
            .status()
            .map_err(|error| error.to_string())?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("Could not open {validated}"))
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_error_preserves_last_observation_and_clears_on_recovery() {
        let state = DoctorState::default();
        state
            .record(Ok(DoctorObservation {
                findings: 0,
                observed_at_unix_ms: 42,
                items: Vec::new(),
            }))
            .unwrap();
        assert!(state.record(Err("layout unreadable".into())).is_err());
        let status = state.0.lock().unwrap().clone();
        let json = serde_json::to_value(status).unwrap();
        assert_eq!(json["error"], "layout unreadable");
        assert_eq!(json["observation"]["observed_at_unix_ms"], 42);
        state
            .record(Ok(DoctorObservation {
                findings: 2,
                observed_at_unix_ms: 100,
                items: vec![DoctorFinding {
                    kind: "volume",
                    target: "Stash".into(),
                    summary: "Volume is absent".into(),
                    detail: Some("/Volumes/Stash".into()),
                }],
            }))
            .unwrap();
        let status = state.0.lock().unwrap();
        assert!(status.error.is_none());
        let obs = status.observation.as_ref().unwrap();
        assert_eq!(obs.findings, 2);
        assert_eq!(obs.items.len(), 1);
    }

    #[test]
    fn validate_https_url_accepts_https_and_refuses_other_schemes() {
        assert_eq!(
            validate_https_url("https://app.test").unwrap(),
            "https://app.test"
        );
        assert_eq!(
            validate_https_url("https://app.test:8443/path").unwrap(),
            "https://app.test:8443/path"
        );
        assert!(validate_https_url("http://app.test").is_err());
        assert!(validate_https_url("file:///etc/passwd").is_err());
        assert!(validate_https_url("https://").is_err());
        assert!(validate_https_url("https://app.test/a b").is_err());
    }
}
