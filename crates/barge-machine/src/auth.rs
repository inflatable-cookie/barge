//! Shared LAN request authentication and owner-only key storage.
use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

/// Client ID request header for per-client LAN keys.
pub const CLIENT_ID: &str = "x-barge-client-id";
/// Timestamp request header.
pub const TIMESTAMP: &str = "x-barge-timestamp";
/// Nonce request header.
pub const NONCE: &str = "x-barge-nonce";
/// MAC request header.
pub const SIGNATURE: &str = "x-barge-signature";
/// Presence on a paired response advertises response authentication v1.
pub const RESPONSE_SIGNATURE: &str = "x-barge-response-signature";

type HmacSha256 = Hmac<Sha256>;

pub(crate) fn key_fingerprint(key: &[u8]) -> [u8; 32] {
    Sha256::digest(key).into()
}

/// Authenticate a daemon's replies to one verified request. The request MAC
/// binds the method, URL, nonce and request body. A separate domain prevents
/// a reply from being used as a signed request.
#[derive(Clone)]
pub struct ResponseMac {
    key: zeroize::Zeroizing<Vec<u8>>,
    request: String,
}

impl std::fmt::Debug for ResponseMac {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponseMac").finish_non_exhaustive()
    }
}

impl ResponseMac {
    /// Bind replies to the given request MAC.
    pub fn new(key: &[u8], request_signature: &str) -> Self {
        Self {
            key: zeroize::Zeroizing::new(key.to_vec()),
            request: request_signature.to_owned(),
        }
    }

    fn mac(&self, status: u16, kind: &str, body: &[u8]) -> Option<HmacSha256> {
        let mut mac = HmacSha256::new_from_slice(&self.key).ok()?;
        mac.update(format!("barge-response-v1\n{}\n{status}\n{kind}\n", self.request).as_bytes());
        mac.update(body);
        Some(mac)
    }

    /// Sign an HTTP response or one frame in its stream.
    pub fn sign(&self, status: u16, kind: &str, body: &[u8]) -> Option<String> {
        Some(hex(&self.mac(status, kind, body)?.finalize().into_bytes()))
    }

    /// Sign a response whose body arrives in pieces.
    pub fn signer(&self, status: u16, kind: &str) -> Option<ResponseSigner> {
        self.mac(status, kind, b"").map(ResponseSigner)
    }

    /// Verify a response or stream frame in constant time.
    pub fn verify(&self, status: u16, kind: &str, body: &[u8], tag: &str) -> bool {
        decode(tag, 32).is_some_and(|tag| {
            self.mac(status, kind, body)
                .is_some_and(|mac| mac.verify_slice(&tag).is_ok())
        })
    }
}

/// A response signature taken over a body piece by piece.
pub struct ResponseSigner(HmacSha256);

impl std::fmt::Debug for ResponseSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResponseSigner").finish_non_exhaustive()
    }
}

impl ResponseSigner {
    /// Add the next piece of the body.
    pub fn update(&mut self, body: &[u8]) {
        self.0.update(body);
    }

    /// The same tag [`ResponseMac::sign`] gives the whole body.
    pub fn finish(self) -> String {
        hex(&self.0.finalize().into_bytes())
    }
}

/// Encode bytes as lowercase hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Decode a fixed-length lowercase hexadecimal value.
pub fn decode(value: &str, length: usize) -> Option<Vec<u8>> {
    if value.len() != length * 2
        || !value
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return None;
    }
    (0..length)
        .map(|i| u8::from_str_radix(&value[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

/// Generate cryptographically random bytes.
pub fn random(length: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0; length];
    getrandom::fill(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    Ok(bytes)
}

fn mac(
    key: &[u8],
    method: &str,
    path: &str,
    timestamp: &str,
    nonce: &str,
    body_sha256: &str,
) -> Option<HmacSha256> {
    let mut mac = HmacSha256::new_from_slice(key).ok()?;
    mac.update(format!("{method}\n{path}\n{timestamp}\n{nonce}\n{body_sha256}").as_bytes());
    Some(mac)
}

/// Sign a request and its body.
pub fn sign(
    key: &[u8],
    method: &str,
    path: &str,
    timestamp: &str,
    nonce: &str,
    body: &[u8],
) -> Option<String> {
    sign_digest(
        key,
        method,
        path,
        timestamp,
        nonce,
        &hex(&Sha256::digest(body)),
    )
}

/// Sign a request whose body has already been hashed.
pub fn sign_digest(
    key: &[u8],
    method: &str,
    path: &str,
    timestamp: &str,
    nonce: &str,
    body_sha256: &str,
) -> Option<String> {
    Some(hex(&mac(key, method, path, timestamp, nonce, body_sha256)?
        .finalize()
        .into_bytes()))
}

/// Verify a request MAC in constant time.
pub fn verify(
    key: &[u8],
    method: &str,
    path: &str,
    timestamp: &str,
    nonce: &str,
    body: &[u8],
    signature: &str,
) -> bool {
    verify_digest(
        key,
        method,
        path,
        timestamp,
        nonce,
        &hex(&Sha256::digest(body)),
        signature,
    )
}

/// Verify the MAC over a body's SHA-256 digest in constant time.
pub fn verify_digest(
    key: &[u8],
    method: &str,
    path: &str,
    timestamp: &str,
    nonce: &str,
    body_sha256: &str,
    signature: &str,
) -> bool {
    decode(signature, 32).is_some_and(|signature| {
        mac(key, method, path, timestamp, nonce, body_sha256)
            .is_some_and(|mac| mac.verify_slice(&signature).is_ok())
    })
}

/// Atomically replace a key without ever creating a world-readable file.
#[cfg(unix)]
pub fn write_key(path: &Path, key: &str) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("key path has no parent"))?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(".barge-key-{}", hex(&random(16)?)));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(key.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn signatures_bind_all_fields_and_reject_bad_hex() {
        let key = [7; 32];
        let signature = sign(&key, "POST", "/path", "123", "nonce", b"body").unwrap();
        assert!(verify(
            &key, "POST", "/path", "123", "nonce", b"body", &signature
        ));
        for i in 0..32 {
            let mut changed = decode(&signature, 32).unwrap();
            changed[i] ^= 1;
            assert!(!verify(
                &key,
                "POST",
                "/path",
                "123",
                "nonce",
                b"body",
                &hex(&changed)
            ));
        }
        assert!(!verify(
            &key, "GET", "/path", "123", "nonce", b"body", &signature
        ));
        assert!(decode("AB", 1).is_none());
        assert!(decode("abc", 2).is_none());
    }

    #[test]
    fn key_is_owner_only() {
        let temp = barge::testing::TempDir::new("machine-key").unwrap();
        let path = temp.child("key");
        write_key(&path, "secret").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "secret");
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
