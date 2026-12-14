//! Shared admission, secret validation and worker creation.

use std::sync::Arc;
use std::thread;

use barge_machine::{
    unseal_json, validate_host, ResolvedSecret, RunStartRequest, RunStartResponse, SealContext,
    SEAL_PURPOSE_RUN_SECRETS,
};

use super::registry::{RunHandle, SlotGuard};
use super::service::Service;
use super::{
    declare_area, exec, git, validate_repo, validate_request_id, RunError, RunManager, LOGS_AREA,
    LOGS_ROOT_ID,
};

impl RunManager {
    /// Handle `POST /v1/runs/start`. Validates inputs, enforces slot
    /// exclusivity, and spawns the background executor thread.
    pub fn start(
        self: &Arc<Self>,
        request: RunStartRequest,
    ) -> std::result::Result<RunStartResponse, RunError> {
        let response = RunStartResponse::new(request.request_id.clone());
        self.start_work(request, None)?;
        Ok(response)
    }

    pub(super) fn start_work(
        self: &Arc<Self>,
        mut request: RunStartRequest,
        service: Option<(Service, String)>,
    ) -> std::result::Result<Arc<RunHandle>, RunError> {
        let volume = self.require_enabled()?.to_string();
        let image = match &request.image {
            Some(name) => {
                barge::run::validate_image_profile(name).map_err(|error| RunError::Conflict {
                    code: "refused",
                    message: error.to_string(),
                })?;
                Some(self.images.get(name).ok_or_else(|| RunError::Conflict {
                    code: "refused",
                    message: format!(
                        "run image profile {name:?} is not configured on this machine"
                    ),
                })?)
            }
            None => self.image.as_ref(),
        };
        if image.is_none() {
            self.native_ready().map_err(|reason| RunError::Conflict {
                code: "native_isolation_unavailable",
                message: reason,
            })?;
            if service.is_some() && self.native_is_unit() {
                return Err(RunError::Conflict {
                    code: "native_service_isolation_unsupported",
                    message: "a service without a container image cannot run with runs.isolation \"unit\" yet"
                        .to_string(),
                });
            }
        }
        if !request
            .required_labels
            .iter()
            .all(|label| self.labels.contains(label))
        {
            return Err(RunError::Conflict {
                code: "labels_mismatch",
                message: "required run labels are missing on this machine".to_string(),
            });
        }
        validate_request_id(&request.request_id)?;
        validate_repo(&request.repo)?;
        git::validate_commit_sha(&request.base).map_err(|e| RunError::BadRequest(e.to_string()))?;
        if request.expected_tree.trim().is_empty() {
            return Err(RunError::BadRequest(
                "expected_tree must not be empty".to_string(),
            ));
        }
        if request.command.is_empty() || request.command[0].trim().is_empty() {
            return Err(RunError::BadRequest(
                "command argv must not be empty".to_string(),
            ));
        }
        if service.is_none() && request.budget_ms == 0 {
            return Err(RunError::BadRequest(
                "budget_ms must be greater than zero".to_string(),
            ));
        }
        request
            .version
            .validate_phases(request.prepare.as_deref(), request.command_offline)
            .map_err(|error| RunError::BadRequest(error.to_string()))?;
        request.cwd = barge::run::validate_cwd(request.cwd.as_deref())
            .map_err(|error| RunError::BadRequest(error.to_string()))?;
        request
            .version
            .validate_submodules(request.submodules)
            .map_err(|error| RunError::BadRequest(error.to_string()))?;
        if request.version.is_legacy()
            && (request.sealed_secrets.is_some()
                || !request.git_relay_phases.is_empty()
                || !request.git_relay_hosts.is_empty())
        {
            return Err(RunError::BadRequest(
                "sealed_secrets, git_relay_phases and git_relay_hosts require run version 2"
                    .to_string(),
            ));
        }
        for host in &request.git_relay_hosts {
            validate_host(host).map_err(|error| RunError::BadRequest(error.to_string()))?;
        }
        if request.command_offline && image.is_none() {
            return Err(RunError::BadRequest(
                "command_offline requires a configured runs.image".to_string(),
            ));
        }
        exec::validate_caller_env(&request.env, request.version)
            .map_err(|e| RunError::BadRequest(e.to_string()))?;
        self.validate_outputs(&request)?;

        let request_digest = service
            .as_ref()
            .map_or_else(|| request.request_digest(), |(_, digest)| digest.clone());
        let secrets = if let Some(sealed) = request.sealed_secrets.take() {
            let key = self.sealing_key.as_deref().ok_or_else(|| {
                RunError::Internal("daemon sealing key is not configured".to_string())
            })?;
            let context = SealContext {
                purpose: SEAL_PURPOSE_RUN_SECRETS,
                run_id: &request.request_id,
                machine_id: &self.machine_id,
                request_digest: &request_digest,
            };
            let decoded: Vec<ResolvedSecret> = unseal_json(key, &context, &sealed)
                .map_err(|_| RunError::BadRequest("cannot unseal run secrets".to_string()))?;
            for secret in &decoded {
                if secret.phases.is_empty() {
                    return Err(RunError::BadRequest(format!(
                        "sealed secret {:?} has no allowed phases",
                        secret.name
                    )));
                }
                secret.present.validate().map_err(|error| {
                    RunError::BadRequest(format!("sealed secret {:?}: {error}", secret.name))
                })?;
            }
            if !self.registry.claim_sealed_payload(sealed.digest()) {
                return Err(RunError::Conflict {
                    code: "replayed_secret",
                    message: "sealed secret payload has already been used".to_string(),
                });
            }
            decoded
        } else {
            Vec::new()
        };
        if !request.git_relay_phases.is_empty() && self.sealing_key.is_none() {
            return Err(RunError::Internal(
                "daemon sealing key is not configured for git_relay".to_string(),
            ));
        }

        let now = self.clock.now_unix_ms();
        // Refuse a reused request_id whose on-disk log metadata already exists.
        if let Ok(barge) = self.open_barge() {
            if let Ok(logs_area) = declare_area(&barge, &volume, LOGS_AREA) {
                if let Ok(root) = logs_area.resolve(LOGS_ROOT_ID) {
                    if self.log_store(root.path).exists(&request.request_id, now) {
                        return Err(RunError::Conflict {
                            code: "duplicate_run",
                            message: format!(
                                "run {:?} already has a retained log",
                                request.request_id
                            ),
                        });
                    }
                }
            }
        }

        let repo_hash = git::repo_hash(&request.repo);
        let (handle, staged_upload) = self.registry.register_run(
            &request.request_id,
            request_digest,
            &request.repo,
            &repo_hash,
            request.slot,
            now,
            service.map(|(service, _)| service),
        )?;

        let slot_guard = handle
            .service()
            .is_none()
            .then(|| SlotGuard::new(Arc::clone(&self.registry), repo_hash.clone(), request.slot));
        let manager = Arc::clone(self);
        let image = image.cloned();
        let id = request.request_id.clone();
        let worker_handle = Arc::clone(&handle);
        if let Err(error) = thread::Builder::new().spawn(move || {
            worker_handle.with_lease_watch(manager.clock.as_ref(), || {
                manager.execute_run(
                    &volume,
                    request,
                    image,
                    secrets,
                    repo_hash,
                    staged_upload,
                    Arc::clone(&worker_handle),
                    slot_guard,
                );
            });
        }) {
            self.registry.discard_run(&id);
            return Err(RunError::Internal(format!(
                "cannot spawn run worker: {error}"
            )));
        }

        Ok(handle)
    }
}
