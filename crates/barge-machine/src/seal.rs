//! Ephemeral X25519 + HKDF-SHA256 + XChaCha20-Poly1305 sealing for run secrets
//! and relayed Git credentials.
//!
//! Each sealed payload uses a fresh ephemeral X25519 keypair, derives a
//! 256-bit AEAD key with HKDF-SHA256 using `salt = ephemeral_pub ||
//! recipient_pub` and `info = "barge-seal-v1"`, and authenticates a
//! length-prefixed associated-data binding over the purpose, run ID, machine
//! ID and request digest.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{Key, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::{auth, base64, parse_public_key, Error, ErrorKind, KeyPair, Result};

const SEAL_HKDF_INFO: &[u8] = b"barge-seal-v1";
const SEAL_AAD_DOMAIN: &[u8] = b"barge-seal-aad-v1";
const NONCE_BYTES: usize = 24;

/// Purpose tag for the run-start named secrets payload.
pub const SEAL_PURPOSE_RUN_SECRETS: &str = "run-secrets";

/// Purpose tag prefix for one Git credential relay answer.
pub fn git_relay_seal_purpose(credential_id: &str) -> String {
    format!("git-relay:{credential_id}")
}

/// Associated-data binding that ties a [`SealedPayload`] to one machine, one
/// run, one request digest and one protocol purpose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SealContext<'a> {
    /// Domain purpose (for example `"run-secrets"` or `"git-relay:<id>"`).
    pub purpose: &'a str,
    /// Run request ID.
    pub run_id: &'a str,
    /// Stable daemon machine ID.
    pub machine_id: &'a str,
    /// SHA-256 digest of the non-secret run start request fields.
    pub request_digest: &'a str,
}

impl SealContext<'_> {
    fn encode_aad(&self) -> Vec<u8> {
        let fields = [
            self.purpose,
            self.run_id,
            self.machine_id,
            self.request_digest,
        ];
        let total =
            SEAL_AAD_DOMAIN.len() + fields.iter().map(|field| 4 + field.len()).sum::<usize>();
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(SEAL_AAD_DOMAIN);
        for field in fields {
            let len = u32::try_from(field.len()).unwrap_or(u32::MAX);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(field.as_bytes());
        }
        out
    }
}

/// Encrypted secret payload sealed to a remote daemon's static X25519 key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SealedPayload {
    /// Sender's ephemeral 32-byte X25519 public key (64 lowercase hex chars).
    pub ephemeral_public_key: String,
    /// Random 24-byte XChaCha20-Poly1305 nonce (48 lowercase hex chars).
    pub nonce: String,
    /// Base64-encoded ciphertext and 16-byte Poly1305 authentication tag.
    pub ciphertext_base64: String,
}

impl SealedPayload {
    /// Stable SHA-256 digest of the sealed payload, used for replay detection.
    pub fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.ephemeral_public_key.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.nonce.as_bytes());
        hasher.update(b"\0");
        hasher.update(self.ciphertext_base64.as_bytes());
        auth::hex(&hasher.finalize())
    }
}

/// Seal `plaintext` to `recipient_public` bound to `context`.
pub fn seal(
    recipient_public: &[u8; 32],
    context: &SealContext<'_>,
    plaintext: &[u8],
) -> Result<SealedPayload> {
    let ephemeral = KeyPair::generate()?;
    let shared = ephemeral.diffie_hellman(recipient_public)?;
    let key = derive_aead_key(&ephemeral.public_key_bytes(), recipient_public, &shared)?;
    let nonce_vec = auth::random(NONCE_BYTES).map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!("cannot generate seal nonce: {error}"),
        )
    })?;
    let nonce_bytes: [u8; NONCE_BYTES] = nonce_vec
        .try_into()
        .map_err(|_| Error::new(ErrorKind::Io, "seal nonce length mismatch"))?;
    let aad = context.encode_aad();
    let cipher = XChaCha20Poly1305::new(Key::from_slice(&*key));
    let ciphertext = cipher
        .encrypt(
            XNonce::from_slice(&nonce_bytes),
            Payload {
                msg: plaintext,
                aad: &aad,
            },
        )
        .map_err(|_| Error::new(ErrorKind::Io, "cannot seal secret payload"))?;
    Ok(SealedPayload {
        ephemeral_public_key: ephemeral.public_key_hex(),
        nonce: auth::hex(&nonce_bytes),
        ciphertext_base64: base64::encode(&ciphertext),
    })
}

/// Unseal `payload` using `recipient`'s static X25519 key and verify `context`.
pub fn unseal(
    recipient: &KeyPair,
    context: &SealContext<'_>,
    payload: &SealedPayload,
) -> Result<Zeroizing<Vec<u8>>> {
    let ephemeral_pub = parse_public_key(&payload.ephemeral_public_key)
        .map_err(|_| Error::refused("invalid sealed payload ephemeral public key"))?;
    let nonce_vec = auth::decode(payload.nonce.trim(), NONCE_BYTES)
        .ok_or_else(|| Error::refused("invalid sealed payload nonce"))?;
    let ciphertext = base64::decode(&payload.ciphertext_base64)
        .ok_or_else(|| Error::refused("invalid sealed payload ciphertext encoding"))?;
    let shared = recipient
        .diffie_hellman(&ephemeral_pub)
        .map_err(|_| Error::refused("invalid sealed payload key exchange"))?;
    let key = derive_aead_key(&ephemeral_pub, &recipient.public_key_bytes(), &shared)?;
    let aad = context.encode_aad();
    let cipher = XChaCha20Poly1305::new(Key::from_slice(&*key));
    let plaintext = cipher
        .decrypt(
            XNonce::from_slice(&nonce_vec),
            Payload {
                msg: &ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| Error::refused("sealed secret payload authentication failed"))?;
    Ok(Zeroizing::new(plaintext))
}

/// Serialize `value` as JSON and seal it to `recipient_public`.
pub fn seal_json<T: Serialize>(
    recipient_public: &[u8; 32],
    context: &SealContext<'_>,
    value: &T,
) -> Result<SealedPayload> {
    let bytes = Zeroizing::new(
        serde_json::to_vec(value)
            .map_err(|_| Error::new(ErrorKind::Io, "cannot encode secret payload"))?,
    );
    seal(recipient_public, context, &bytes)
}

/// Unseal `payload` and deserialize its JSON body without exposing plaintext in errors.
pub fn unseal_json<T: DeserializeOwned>(
    recipient: &KeyPair,
    context: &SealContext<'_>,
    payload: &SealedPayload,
) -> Result<T> {
    let bytes = unseal(recipient, context, payload)?;
    serde_json::from_slice(&bytes).map_err(|_| Error::refused("sealed secret payload is malformed"))
}

fn derive_aead_key(
    ephemeral_pub: &[u8; 32],
    recipient_pub: &[u8; 32],
    shared: &[u8; 32],
) -> Result<Zeroizing<[u8; 32]>> {
    let mut salt = [0_u8; 64];
    salt[..32].copy_from_slice(ephemeral_pub);
    salt[32..].copy_from_slice(recipient_pub);
    let hk = Hkdf::<Sha256>::new(Some(&salt), shared);
    let mut key = Zeroizing::new([0_u8; 32]);
    hk.expand(SEAL_HKDF_INFO, &mut *key)
        .map_err(|_| Error::new(ErrorKind::Io, "HKDF expansion failed"))?;
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_context() -> SealContext<'static> {
        SealContext {
            purpose: SEAL_PURPOSE_RUN_SECRETS,
            run_id: "run-123",
            machine_id: "mid-abc",
            request_digest: "sha256:0123456789abcdef",
        }
    }

    #[test]
    fn seal_round_trips_and_rejects_tampering_wrong_context_or_wrong_key() {
        let daemon = KeyPair::generate().unwrap();
        let other = KeyPair::generate().unwrap();
        let ctx = sample_context();
        let secret = b"super-secret-sentinel-value";

        let sealed = seal(&daemon.public_key_bytes(), &ctx, secret).unwrap();
        let opened = unseal(&daemon, &ctx, &sealed).unwrap();
        assert_eq!(&*opened, secret);

        // Wrong recipient key fails.
        assert_eq!(
            unseal(&other, &ctx, &sealed).unwrap_err().kind(),
            ErrorKind::Refused
        );

        // Wrong run ID fails.
        let wrong_run = SealContext {
            run_id: "run-other",
            ..ctx
        };
        assert_eq!(
            unseal(&daemon, &wrong_run, &sealed).unwrap_err().kind(),
            ErrorKind::Refused
        );

        // Wrong machine ID fails.
        let wrong_machine = SealContext {
            machine_id: "mid-other",
            ..ctx
        };
        assert_eq!(
            unseal(&daemon, &wrong_machine, &sealed).unwrap_err().kind(),
            ErrorKind::Refused
        );

        // Wrong request digest fails.
        let wrong_digest = SealContext {
            request_digest: "sha256:ffffffffffffffff",
            ..ctx
        };
        assert_eq!(
            unseal(&daemon, &wrong_digest, &sealed).unwrap_err().kind(),
            ErrorKind::Refused
        );

        // Wrong purpose fails.
        let wrong_purpose = SealContext {
            purpose: "git-relay:req-1",
            ..ctx
        };
        assert_eq!(
            unseal(&daemon, &wrong_purpose, &sealed).unwrap_err().kind(),
            ErrorKind::Refused
        );

        // Tampered ciphertext fails.
        let mut tampered = sealed.clone();
        let mut bytes = base64::decode(&tampered.ciphertext_base64).unwrap();
        bytes[0] ^= 0xff;
        tampered.ciphertext_base64 = base64::encode(&bytes);
        assert_eq!(
            unseal(&daemon, &ctx, &tampered).unwrap_err().kind(),
            ErrorKind::Refused
        );

        // Ciphertext and Debug output never contain the plaintext.
        let encoded = serde_json::to_string(&sealed).unwrap();
        assert!(!encoded.contains("super-secret-sentinel-value"));
        assert!(!format!("{sealed:?}").contains("super-secret-sentinel-value"));
    }
}
