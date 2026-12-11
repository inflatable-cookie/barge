//! Pending pairing requests: two-minute lifetime, X25519 + HKDF key derivation
//! and six-digit code verification.

use std::collections::HashMap;
use std::sync::Mutex;

use barge_machine::{
    auth, pairing_commitment, parse_public_key, KeyPair, PairResponse, PairRole, PairStatus,
    PairStatusResponse, PairedClient, PendingPairRequest, PAIR_COMMIT_RESPONSE_SCHEMA,
};

use crate::state::DaemonState;

/// How long a pairing request stays pending before expiring.
pub const PAIR_TTL_MS: u64 = 120_000;
const RETAIN_DECIDED_MS: u64 = 300_000;
const MAX_PENDING: usize = 16;

enum Decision {
    Committed {
        commitment: String,
        daemon_keys: KeyPair,
    },
    Pending {
        key: zeroize::Zeroizing<[u8; 32]>,
    },
    Approving,
    Approved {
        client_id: String,
        decided_at_ms: u64,
    },
    Denied {
        decided_at_ms: u64,
    },
    Expired {
        expired_at_ms: u64,
    },
}

impl std::fmt::Debug for Decision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Committed { .. } => "Committed",
            Self::Pending { .. } => "Pending",
            Self::Approving => "Approving",
            Self::Approved { .. } => "Approved",
            Self::Denied { .. } => "Denied",
            Self::Expired { .. } => "Expired",
        })
    }
}

#[derive(Debug)]
struct Entry {
    request_id: String,
    client_name: String,
    code: String,
    created_at_ms: u64,
    expires_at_ms: u64,
    decision: Decision,
}

#[derive(Debug)]
pub enum PairStartError {
    InvalidInput(String),
    TooManyPending,
    Internal(String),
}

#[derive(Debug)]
pub enum PairDecisionError {
    NotFound,
    AwaitingReveal,
    InvalidReveal,
    AlreadyDecided(PairStatus),
    Expired,
    Internal(String),
}

#[derive(Debug, Default)]
pub struct PairingStore {
    entries: Mutex<HashMap<String, Entry>>,
}

impl PairingStore {
    pub fn start(
        &self,
        client_name: &str,
        client_public_hex: &str,
        now_ms: u64,
    ) -> std::result::Result<(PairResponse, String), PairStartError> {
        let client_public = parse_public_key(client_public_hex)
            .map_err(|e| PairStartError::InvalidInput(e.message().to_string()))?;
        let daemon_keys = new_keypair()?;
        let derived = daemon_keys
            .derive(&client_public, PairRole::Daemon)
            .map_err(|e| PairStartError::InvalidInput(e.message().to_string()))?;
        let code = derived.code().to_owned();
        let response = self.insert(
            client_name,
            daemon_keys.public_key_hex(),
            Decision::Pending {
                key: zeroize::Zeroizing::new(*derived.key()),
            },
            code.clone(),
            now_ms,
        )?;
        Ok((response, code))
    }

    pub fn commit(
        &self,
        client_name: &str,
        commitment: &str,
        now_ms: u64,
    ) -> std::result::Result<PairResponse, PairStartError> {
        if auth::decode(commitment, 32).is_none() {
            return Err(PairStartError::InvalidInput(
                "commitment must be 64 lowercase hexadecimal characters".into(),
            ));
        }
        let daemon_keys = new_keypair()?;
        let mut response = self.insert(
            client_name,
            daemon_keys.public_key_hex(),
            Decision::Committed {
                commitment: commitment.to_owned(),
                daemon_keys,
            },
            String::new(),
            now_ms,
        )?;
        response.schema = PAIR_COMMIT_RESPONSE_SCHEMA.to_owned();
        Ok(response)
    }

    fn insert(
        &self,
        client_name: &str,
        public_key: String,
        decision: Decision,
        code: String,
        now_ms: u64,
    ) -> std::result::Result<PairResponse, PairStartError> {
        let client_name = client_name.trim();
        if client_name.is_empty()
            || client_name.len() > 64
            || client_name.chars().any(char::is_control)
        {
            return Err(PairStartError::InvalidInput(
                "client_name must be 1-64 printable characters".to_string(),
            ));
        }
        let request_id =
            auth::hex(&auth::random(16).map_err(|e| {
                PairStartError::Internal(format!("cannot generate request ID: {e}"))
            })?);
        let expires_at_ms = now_ms.saturating_add(PAIR_TTL_MS);
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune(&mut entries, now_ms);
        let active = entries
            .values()
            .filter(|entry| entry.decision.awaiting_decision())
            .count();
        if active >= MAX_PENDING {
            return Err(PairStartError::TooManyPending);
        }
        entries.insert(
            request_id.clone(),
            Entry {
                request_id: request_id.clone(),
                client_name: client_name.to_owned(),
                code,
                created_at_ms: now_ms,
                expires_at_ms,
                decision,
            },
        );
        Ok(PairResponse::new(request_id, public_key, expires_at_ms))
    }

    pub fn reveal(
        &self,
        request_id: &str,
        public_key: &str,
        now_ms: u64,
    ) -> std::result::Result<(String, String), PairDecisionError> {
        let public_key =
            parse_public_key(public_key).map_err(|_| PairDecisionError::InvalidReveal)?;
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        prune(&mut entries, now_ms);
        let entry = entries
            .get_mut(request_id)
            .ok_or(PairDecisionError::NotFound)?;
        let Decision::Committed {
            commitment,
            daemon_keys,
        } = &entry.decision
        else {
            return Err(PairDecisionError::InvalidReveal);
        };
        if pairing_commitment(&public_key) != *commitment {
            return Err(PairDecisionError::InvalidReveal);
        }
        let derived = daemon_keys
            .derive_v2(&public_key, PairRole::Daemon)
            .map_err(|_| PairDecisionError::InvalidReveal)?;
        entry.code = derived.code().to_owned();
        entry.decision = Decision::Pending {
            key: zeroize::Zeroizing::new(*derived.key()),
        };
        Ok((entry.client_name.clone(), entry.code.clone()))
    }

    pub fn status(&self, request_id: &str, now_ms: u64) -> Option<PairStatusResponse> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune(&mut entries, now_ms);
        let entry = entries.get_mut(request_id)?;
        advance_expiry(entry, now_ms);
        let (status, client_id) = match &entry.decision {
            Decision::Committed { .. } | Decision::Pending { .. } | Decision::Approving => {
                (PairStatus::Pending, None)
            }
            Decision::Approved { client_id, .. } => (PairStatus::Approved, Some(client_id.clone())),
            Decision::Denied { .. } => (PairStatus::Denied, None),
            Decision::Expired { .. } => (PairStatus::Expired, None),
        };
        Some(PairStatusResponse::new(
            entry.request_id.clone(),
            status,
            client_id,
        ))
    }

    pub fn pending(&self, now_ms: u64) -> Vec<PendingPairRequest> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune(&mut entries, now_ms);
        let mut list: Vec<PendingPairRequest> = entries
            .values()
            .filter(|entry| matches!(entry.decision, Decision::Pending { .. }))
            .map(|entry| PendingPairRequest {
                request_id: entry.request_id.clone(),
                client_name: entry.client_name.clone(),
                code: entry.code.clone(),
                created_at_unix_ms: entry.created_at_ms,
                expires_at_unix_ms: entry.expires_at_ms,
            })
            .collect();
        list.sort_by_key(|item| item.created_at_unix_ms);
        list
    }

    pub fn approve(
        &self,
        request_id: &str,
        state: &DaemonState,
        now_ms: u64,
    ) -> std::result::Result<PairedClient, PairDecisionError> {
        let (client_name, key) = {
            let mut entries = self
                .entries
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            prune(&mut entries, now_ms);
            let entry = entries
                .get_mut(request_id)
                .ok_or(PairDecisionError::NotFound)?;
            advance_expiry(entry, now_ms);
            match &entry.decision {
                Decision::Pending { key } => {
                    let key = key.clone();
                    entry.decision = Decision::Approving;
                    (entry.client_name.clone(), key)
                }
                Decision::Committed { .. } => return Err(PairDecisionError::AwaitingReveal),
                Decision::Approving | Decision::Approved { .. } => {
                    return Err(PairDecisionError::AlreadyDecided(PairStatus::Approved))
                }
                Decision::Denied { .. } => {
                    return Err(PairDecisionError::AlreadyDecided(PairStatus::Denied))
                }
                Decision::Expired { .. } => return Err(PairDecisionError::Expired),
            }
        };

        let record = match state.add_client(&client_name, &key, now_ms) {
            Ok(record) => record,
            Err(e) => {
                let mut entries = self
                    .entries
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(entry) = entries.get_mut(request_id) {
                    if matches!(entry.decision, Decision::Approving) {
                        entry.decision = Decision::Pending { key };
                    }
                }
                return Err(PairDecisionError::Internal(e.message().to_string()));
            }
        };

        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = entries.get_mut(request_id) {
            entry.decision = Decision::Approved {
                client_id: record.id.clone(),
                decided_at_ms: now_ms,
            };
        }
        Ok(record.summary())
    }

    pub fn deny(
        &self,
        request_id: &str,
        now_ms: u64,
    ) -> std::result::Result<(), PairDecisionError> {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune(&mut entries, now_ms);
        let entry = entries
            .get_mut(request_id)
            .ok_or(PairDecisionError::NotFound)?;
        advance_expiry(entry, now_ms);
        match &entry.decision {
            Decision::Committed { .. } | Decision::Pending { .. } => {
                entry.decision = Decision::Denied {
                    decided_at_ms: now_ms,
                };
                Ok(())
            }
            Decision::Approving | Decision::Approved { .. } => {
                Err(PairDecisionError::AlreadyDecided(PairStatus::Approved))
            }
            Decision::Denied { .. } => Err(PairDecisionError::AlreadyDecided(PairStatus::Denied)),
            Decision::Expired { .. } => Err(PairDecisionError::Expired),
        }
    }
}

impl Decision {
    fn awaiting_decision(&self) -> bool {
        matches!(self, Self::Committed { .. } | Self::Pending { .. })
    }
}

fn new_keypair() -> std::result::Result<KeyPair, PairStartError> {
    KeyPair::generate().map_err(|e| PairStartError::Internal(e.message().to_string()))
}

fn advance_expiry(entry: &mut Entry, now_ms: u64) {
    if entry.decision.awaiting_decision() && now_ms >= entry.expires_at_ms {
        entry.decision = Decision::Expired {
            expired_at_ms: entry.expires_at_ms,
        };
    }
}

fn prune(entries: &mut HashMap<String, Entry>, now_ms: u64) {
    for entry in entries.values_mut() {
        advance_expiry(entry, now_ms);
    }
    entries.retain(|_, entry| match entry.decision {
        Decision::Committed { .. } | Decision::Pending { .. } | Decision::Approving => true,
        Decision::Approved { decided_at_ms, .. } | Decision::Denied { decided_at_ms } => {
            now_ms.saturating_sub(decided_at_ms) < RETAIN_DECIDED_MS
        }
        Decision::Expired { expired_at_ms } => {
            now_ms.saturating_sub(expired_at_ms) < RETAIN_DECIDED_MS
        }
    });
}
