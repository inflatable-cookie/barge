//! Wire encoding and receipts for remote source uploads.

use std::io::{self, Cursor, Read, Seek};

use barge::run::RunSourceMode;
use sha2::{Digest, Sha256};

use super::source::{Payload, SourceFile, Upload};
use super::{digest, RunEvent, Transport};
use crate::{auth, base64, source_upload, Error, ErrorKind, Result, RunSourceEncoding};
use crate::{RunSourceUpload, RunUploadRequest, RunUploadResponse};

pub(super) struct Transfer {
    pub(super) receipt: RunUploadResponse,
    pub(super) mode: RunSourceMode,
    pub(super) event: RunEvent,
    body: Body,
}

enum Body {
    Json(RunUploadRequest),
    Binary(BinaryUpload),
}

impl Transfer {
    pub(super) fn prepare(id: &str, repo: &str, upload: Upload) -> Result<Option<Self>> {
        let patch_bytes = upload.patch.len();
        let patch_digest = (patch_bytes > 0).then(|| digest(&upload.patch));
        let mut receipt = RunUploadResponse::new(id, repo, false, patch_digest);
        let (body, mode, event) = match upload.source {
            Some(Payload::Binary(encoding, source)) => {
                let source_bytes = usize::try_from(source.bytes)
                    .map_err(|_| Error::refused("run source size exceeds this client's limits"))?;
                let (mode, event) = match encoding {
                    RunSourceEncoding::Seed { .. } => (
                        RunSourceMode::Seed,
                        RunEvent::UploadedSeed {
                            pack_bytes: source_bytes,
                            patch_bytes,
                        },
                    ),
                    RunSourceEncoding::Bundle {} => (
                        RunSourceMode::Bundle,
                        RunEvent::Uploaded {
                            bundle_bytes: source_bytes,
                            patch_bytes,
                        },
                    ),
                    RunSourceEncoding::ArchiveGzip {} => (
                        RunSourceMode::Archive,
                        RunEvent::UploadedArchive {
                            archive_bytes: source_bytes,
                            patch_bytes,
                        },
                    ),
                };
                let metadata = RunSourceUpload {
                    schema: source_upload::SCHEMA.into(),
                    request_id: id.into(),
                    repo: repo.into(),
                    source: encoding,
                    source_bytes: source.bytes,
                    patch_bytes: patch_bytes as u64,
                };
                let (body, source_digest) = BinaryUpload::new(&metadata, source, upload.patch)?;
                match mode {
                    RunSourceMode::Seed => receipt.seed_digest = Some(source_digest),
                    RunSourceMode::Archive => receipt.archive_digest = Some(source_digest),
                    RunSourceMode::Bundle => receipt.bundle_applied = true,
                    RunSourceMode::Unknown => {
                        return Err(Error::refused("cannot upload an unknown source mode"));
                    }
                }
                (Body::Binary(body), mode, event)
            }
            Some(Payload::Archive(file)) => {
                let archive = file.into_bytes()?;
                receipt.archive_digest = Some(digest(&archive));
                let request = RunUploadRequest::new(id, repo, None, encode(&upload.patch))
                    .with_archive(Some(base64::encode(&archive)));
                (
                    Body::Json(request),
                    RunSourceMode::Archive,
                    RunEvent::UploadedArchive {
                        archive_bytes: archive.len(),
                        patch_bytes,
                    },
                )
            }
            Some(Payload::Bundle(file)) => {
                let bundle = file.into_bytes()?;
                receipt.bundle_applied = !bundle.is_empty();
                let request =
                    RunUploadRequest::new(id, repo, encode(&bundle), encode(&upload.patch));
                (
                    Body::Json(request),
                    RunSourceMode::Bundle,
                    RunEvent::Uploaded {
                        bundle_bytes: bundle.len(),
                        patch_bytes,
                    },
                )
            }
            None if patch_bytes == 0 => return Ok(None),
            None => (
                Body::Json(RunUploadRequest::new(id, repo, None, encode(&upload.patch))),
                RunSourceMode::Bundle,
                RunEvent::Uploaded {
                    bundle_bytes: 0,
                    patch_bytes,
                },
            ),
        };
        Ok(Some(Self {
            receipt,
            mode,
            event,
            body,
        }))
    }

    pub(super) fn send(&self, client: &impl Transport) -> Result<RunUploadResponse> {
        match &self.body {
            Body::Binary(body) => client.upload_source(body),
            Body::Json(request) => client.upload(request).map_err(|error| {
                if self.mode == RunSourceMode::Archive
                    && error.kind() == ErrorKind::Refused
                    && error.message().contains("unknown field")
                {
                    Error::refused(format!(
                        "remote daemon does not support tree archive uploads (update barged): {error}"
                    ))
                } else {
                    error
                }
            }),
        }
    }
}

pub(super) struct BinaryUpload {
    prefix: Vec<u8>,
    source: SourceFile,
    patch: Vec<u8>,
    pub(super) length: u64,
    pub(super) sha256: String,
}

impl BinaryUpload {
    fn new(
        metadata: &RunSourceUpload,
        mut source: SourceFile,
        patch: Vec<u8>,
    ) -> Result<(Self, String)> {
        let json = serde_json::to_vec(metadata).map_err(|error| {
            Error::usage(format!("cannot encode source upload metadata: {error}"))
        })?;
        let length = u32::try_from(json.len())
            .ok()
            .filter(|&length| length <= source_upload::MAX_METADATA_BYTES)
            .ok_or_else(|| Error::refused("run source upload metadata exceeds the size limit"))?;
        let mut prefix = length.to_be_bytes().to_vec();
        prefix.extend(json);
        let mut body_hash = Sha256::new();
        let mut source_hash = Sha256::new();
        body_hash.update(&prefix);
        let mut buffer = [0; 64 * 1024];
        loop {
            let count = source.file.read(&mut buffer).map_err(body_error)?;
            if count == 0 {
                break;
            }
            source_hash.update(&buffer[..count]);
            body_hash.update(&buffer[..count]);
        }
        body_hash.update(&patch);
        let length = prefix.len() as u64 + source.bytes + metadata.patch_bytes;
        Ok((
            Self {
                prefix,
                source,
                patch,
                length,
                sha256: auth::hex(&body_hash.finalize()),
            },
            format!("sha256:{}", auth::hex(&source_hash.finalize())),
        ))
    }

    /// Start each send at byte zero, including a retry after losing a receipt.
    pub(super) fn body(&self) -> Result<impl Read + '_> {
        let mut file = &self.source.file;
        file.rewind().map_err(body_error)?;
        Ok(Cursor::new(&self.prefix)
            .chain(file)
            .chain(self.patch.as_slice()))
    }
}

fn encode(bytes: &[u8]) -> Option<String> {
    (!bytes.is_empty()).then(|| base64::encode(bytes))
}

fn body_error(error: io::Error) -> Error {
    Error::new(ErrorKind::Io, format!("cannot read source upload: {error}"))
}
