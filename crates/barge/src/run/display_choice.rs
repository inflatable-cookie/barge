//! Account-local exchange between display runs and the menu-bar app.

use super::{DisplayChoice, OperatorChoice, RunRequest};
use crate::{Barge, Error, Result};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingDisplayChoice {
    pub id: String,
    pub repo: String,
    pub command: String,
    pub deadline_ms: u64,
    answer: Option<DisplayAnswer>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayAnswer {
    Host,
    Remote,
    HostForHour,
}

#[derive(Default, Serialize, Deserialize)]
struct Choices {
    #[serde(default)]
    grant_until_ms: u64,
    #[serde(default)]
    pending: Vec<PendingDisplayChoice>,
}

impl Barge {
    fn display_choices(&self) -> Result<Choices> {
        let path = self.state_dir().join("display-choices.json");
        match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| Error::unknown_state(format!("cannot parse {}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Choices::default()),
            Err(e) => Err(Error::io("cannot read", &path, &e)),
        }
    }
    fn write_display_choices(&self, choices: &Choices) -> Result<()> {
        let bytes = serde_json::to_vec(choices)
            .map_err(|e| Error::unknown_state(format!("cannot encode display choices: {e}")))?;
        crate::state::publish(&self.state_dir().join("display-choices.json"), &bytes)
    }
    /// Pending, unanswered choices whose deadlines have not passed.
    pub fn pending_display_choices(&self) -> Result<Vec<PendingDisplayChoice>> {
        let now = self.core.clock.now_unix_ms();
        Ok(self
            .display_choices()?
            .pending
            .into_iter()
            .filter(|p| p.answer.is_none() && p.deadline_ms > now)
            .collect())
    }
    /// Answer a still-pending choice. Late or duplicate answers have no effect.
    pub fn answer_display_choice(&self, id: &str, answer: DisplayAnswer) -> Result<bool> {
        self.core.ensure_writable()?;
        let _guard = self.core.state.lock()?;
        let now = self.core.clock.now_unix_ms();
        let mut choices = self.display_choices()?;
        let Some(pending) = choices
            .pending
            .iter_mut()
            .find(|p| p.id == id && p.answer.is_none() && p.deadline_ms > now)
        else {
            return Ok(false);
        };
        pending.answer = Some(answer);
        if matches!(answer, DisplayAnswer::HostForHour) {
            choices.grant_until_ms = now.saturating_add(3_600_000);
        }
        self.write_display_choices(&choices)?;
        Ok(true)
    }
}

/// Prompts through account state; a missing app or unanswered prompt selects the host.
#[derive(Debug)]
pub struct AccountDisplayChoice {
    barge: Barge,
}
impl AccountDisplayChoice {
    pub fn new(barge: Barge) -> Self {
        Self { barge }
    }
    fn choose_inner(
        &self,
        request: &RunRequest,
        timeout: Duration,
    ) -> Result<Option<DisplayChoice>> {
        let barge = &self.barge;
        barge.core.ensure_writable()?;
        let id = crate::root::mint_id()?;
        let started = Instant::now();
        {
            let _guard = barge.core.state.lock()?;
            let now = barge.core.clock.now_unix_ms();
            let mut choices = barge.display_choices()?;
            if choices.grant_until_ms > now {
                return Ok(Some(DisplayChoice::Host));
            }
            choices.pending.retain(|p| p.deadline_ms > now);
            choices.pending.push(PendingDisplayChoice {
                id: id.clone(),
                repo: request
                    .source
                    .repo
                    .trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .unwrap_or(&request.source.repo)
                    .trim_end_matches(".git")
                    .to_owned(),
                command: request
                    .command
                    .iter()
                    .take(2)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" "),
                deadline_ms: now
                    .saturating_add(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
                answer: None,
            });
            barge.write_display_choices(&choices)?;
        }
        loop {
            let answer = barge
                .display_choices()?
                .pending
                .into_iter()
                .find(|p| p.id == id)
                .and_then(|p| p.answer);
            if answer.is_some() || started.elapsed() >= timeout {
                let _guard = barge.core.state.lock()?;
                let mut choices = barge.display_choices()?;
                let answer = choices
                    .pending
                    .iter()
                    .find(|p| p.id == id)
                    .and_then(|p| p.answer);
                choices.pending.retain(|p| p.id != id);
                barge.write_display_choices(&choices)?;
                return Ok(answer.map(|a| match a {
                    DisplayAnswer::Remote => DisplayChoice::Remote,
                    DisplayAnswer::Host | DisplayAnswer::HostForHour => DisplayChoice::Host,
                }));
            }
            std::thread::sleep(
                Duration::from_millis(100).min(timeout.saturating_sub(started.elapsed())),
            );
        }
    }
}
impl OperatorChoice for AccountDisplayChoice {
    fn choose(&self, request: &RunRequest, timeout: Duration) -> Option<DisplayChoice> {
        self.choose_inner(request, timeout).ok().flatten()
    }
}
