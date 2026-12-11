//! Receive fixed-length binary uploads into temporary files on the run volume.
//! Framing and the signed body digest are checked before Git sees any bytes.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::Path;

use barge::Barge;
use barge_machine::{auth, source_upload, RunSourceEncoding, RunSourceUpload, RunUploadResponse};
use flate2::read::MultiGzDecoder;
use sha2::{Digest, Sha256};

use super::archive::ArchiveBody;
use super::{declare_area, git, payload_digest, validate_repo, validate_request_id};
use super::{RunError, RunManager, MIRRORS_AREA};

type Result<T> = std::result::Result<T, RunError>;

impl RunManager {
    pub(crate) fn upload_source(
        &self,
        body: &mut impl Read,
        content_length: u64,
        sha256: &str,
    ) -> Result<RunUploadResponse> {
        let volume = self.require_enabled()?;
        let mut body = HashedBody {
            reader: body,
            digest: Sha256::new(),
        };
        let metadata = read_metadata(&mut body, content_length, self.max_seed_bytes)?;

        let barge = self.open_barge()?;
        let area = declare_area(&barge, volume, MIRRORS_AREA)?;
        let location = area.location().map_err(storage_error)?;
        let directory = location.path().ok_or_else(|| {
            RunError::Internal(format!("mirror area is unavailable: {location:?}"))
        })?;
        let free = available_bytes(&barge, volume)?;
        // Git indexes a second copy of a pack before it can enter the mirror.
        let staging_bytes = metadata.source_bytes.saturating_mul(2);
        if staging_bytes > free {
            return Err(RunError::Internal(
                "run volume has insufficient space for the upload".into(),
            ));
        }
        fs::create_dir_all(directory).map_err(storage_error)?;
        let mut source = tempfile::tempfile_in(directory).map_err(storage_error)?;
        let source_digest = receive_source(&mut body, &mut source, metadata.source_bytes)?;
        let mut patch = vec![0; metadata.patch_bytes as usize];
        body.read_exact(&mut patch).map_err(body_error)?;
        if auth::hex(&body.digest.finalize()) != sha256 {
            return Err(RunError::BadRequest(
                "source upload SHA-256 mismatch".into(),
            ));
        }

        let patch = (!patch.is_empty()).then(|| (payload_digest(&patch), patch));
        let patch_digest = patch.as_ref().map(|(digest, _)| digest.clone());
        let mut receipt =
            RunUploadResponse::new(&metadata.request_id, &metadata.repo, false, patch_digest);
        let repo_hash = git::repo_hash(&metadata.repo);
        let archive = match metadata.source {
            RunSourceEncoding::Seed { base, boundaries } => {
                self.ingest_mirror(&barge, volume, &repo_hash, |path| {
                    git::seed::apply(
                        &self.host_env,
                        path,
                        source,
                        metadata.source_bytes,
                        &base,
                        &boundaries,
                    )
                })?;
                receipt.seed_digest = Some(source_digest);
                None
            }
            RunSourceEncoding::Bundle {} => {
                self.ingest_mirror(&barge, volume, &repo_hash, |path| {
                    git::apply_streamed_bundle(&self.host_env, path, source)
                })?;
                receipt.bundle_applied = true;
                None
            }
            RunSourceEncoding::ArchiveGzip {} => {
                let budget = available_bytes(&barge, volume)?;
                let archive = expand_archive(source, directory, budget)?;
                receipt.archive_digest = Some(source_digest.clone());
                Some((source_digest, archive))
            }
        };
        self.registry.stage_upload(
            &metadata.request_id,
            &repo_hash,
            patch,
            archive,
            self.now_unix_ms(),
        );
        Ok(receipt)
    }
}

fn read_metadata(
    body: &mut impl Read,
    content_length: u64,
    max_seed_bytes: u64,
) -> Result<RunSourceUpload> {
    let mut prefix = [0; 4];
    body.read_exact(&mut prefix).map_err(body_error)?;
    let length = u32::from_be_bytes(prefix);
    if length > source_upload::MAX_METADATA_BYTES {
        return Err(RunError::TooLarge(
            "source upload metadata is too large".into(),
        ));
    }
    let mut bytes = vec![0; length as usize];
    body.read_exact(&mut bytes).map_err(body_error)?;
    let metadata: RunSourceUpload = serde_json::from_slice(&bytes).map_err(|error| {
        RunError::BadRequest(format!("invalid source upload metadata: {error}"))
    })?;
    if metadata.schema != source_upload::SCHEMA {
        return Err(RunError::BadRequest(format!(
            "expected source upload schema {}",
            source_upload::SCHEMA
        )));
    }
    validate_request_id(&metadata.request_id)?;
    validate_repo(&metadata.repo)?;

    let framing_length = u64::from(length) + 4;
    if metadata.source_bytes == 0
        || content_length
            .checked_sub(framing_length)
            .and_then(|n| n.checked_sub(metadata.patch_bytes))
            != Some(metadata.source_bytes)
    {
        return Err(RunError::BadRequest(
            "source upload length does not match metadata".into(),
        ));
    }
    if metadata.patch_bytes > source_upload::MAX_LEGACY_SOURCE_BYTES {
        return Err(RunError::TooLarge(
            "run patch exceeds the upload size limit".into(),
        ));
    }
    let limit = match &metadata.source {
        RunSourceEncoding::Seed { base, boundaries } => {
            git::seed::validate_boundaries(base, boundaries)
                .map_err(|error| RunError::BadRequest(error.to_string()))?;
            max_seed_bytes
        }
        RunSourceEncoding::Bundle {} => source_upload::MAX_BUNDLE_BYTES,
        RunSourceEncoding::ArchiveGzip {} => {
            source_upload::MAX_LEGACY_SOURCE_BYTES - metadata.patch_bytes
        }
    };
    if metadata.source_bytes > limit {
        return Err(RunError::TooLarge(format!(
            "run source exceeds its limit of {limit} bytes"
        )));
    }
    Ok(metadata)
}

struct HashedBody<R> {
    reader: R,
    digest: Sha256,
}

impl<R: Read> Read for HashedBody<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.digest.update(&buffer[..count]);
        Ok(count)
    }
}

fn receive_source(body: &mut impl Read, file: &mut File, mut remaining: u64) -> Result<String> {
    let mut buffer = [0; 64 * 1024];
    let mut digest = Sha256::new();
    while remaining > 0 {
        let count = remaining.min(buffer.len() as u64) as usize;
        let chunk = &mut buffer[..count];
        body.read_exact(chunk).map_err(body_error)?;
        file.write_all(chunk).map_err(storage_error)?;
        digest.update(chunk);
        remaining -= count as u64;
    }
    file.rewind().map_err(storage_error)?;
    Ok(format!("sha256:{}", auth::hex(&digest.finalize())))
}

fn expand_archive(source: File, directory: &Path, volume_budget: u64) -> Result<ArchiveBody> {
    let mut tar = tempfile::tempfile_in(directory).map_err(storage_error)?;
    let mut decoder = MultiGzDecoder::new(source);
    let expand_error = |error| RunError::BadRequest(format!("cannot expand gzip archive: {error}"));
    let mut bounded = Read::take(&mut decoder, volume_budget);
    io::copy(&mut bounded, &mut tar).map_err(expand_error)?;
    // Check for excess data without writing past the available volume budget.
    if decoder.read(&mut [0]).map_err(expand_error)? != 0 {
        return Err(RunError::TooLarge(format!(
            "expanded archive exceeds the run volume's available budget of {volume_budget} bytes"
        )));
    }
    let archive = ArchiveBody::File(tar);
    archive
        .validate()
        .map_err(|error| RunError::BadRequest(format!("invalid tree archive: {error}")))?;
    Ok(archive)
}

fn available_bytes(barge: &Barge, volume: &str) -> Result<u64> {
    let space = barge.space(volume).map_err(storage_error)?;
    Ok(space.free_bytes.saturating_sub(space.floor_bytes))
}

fn storage_error(error: impl std::fmt::Display) -> RunError {
    RunError::Internal(format!("cannot stage source on the run volume: {error}"))
}

fn body_error(error: io::Error) -> RunError {
    RunError::BadRequest(format!("cannot read source upload: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    #[test]
    fn upload_framing_enforces_production_size_limits_before_reading_payloads() {
        let seed_limit = crate::config::RunsConfig::default().max_seed_bytes;
        let patch_bytes = 1024;
        for (source, limit) in [
            (
                RunSourceEncoding::Seed {
                    base: "b".repeat(40),
                    boundaries: vec!["a".repeat(40)],
                },
                512 << 20,
            ),
            (RunSourceEncoding::Bundle {}, 512 << 20),
            (RunSourceEncoding::ArchiveGzip {}, (47 << 20) - patch_bytes),
        ] {
            let read = |source_bytes| {
                let metadata = RunSourceUpload {
                    schema: source_upload::SCHEMA.into(),
                    request_id: "upload-limit".into(),
                    repo: "https://example.invalid/repo.git".into(),
                    source: source.clone(),
                    source_bytes,
                    patch_bytes,
                };
                let json = serde_json::to_vec(&metadata).unwrap();
                let mut header = u32::try_from(json.len()).unwrap().to_be_bytes().to_vec();
                header.extend(json);
                let content_length = header.len() as u64 + source_bytes + patch_bytes;
                read_metadata(&mut header.as_slice(), content_length, seed_limit)
            };
            assert_eq!(read(limit).unwrap().source_bytes, limit);
            assert!(matches!(read(limit + 1), Err(RunError::TooLarge(_))));
        }
    }

    #[test]
    fn archive_expansion_respects_the_volume_budget() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.tar.gz");
        let mut gzip = GzEncoder::new(File::create(&source).unwrap(), Compression::fast());
        gzip.write_all(&[0; 1024]).unwrap();
        gzip.finish().unwrap();

        let expand =
            |budget| expand_archive(File::open(&source).unwrap(), directory.path(), budget);
        assert!(expand(1024).is_ok());
        assert!(matches!(expand(1023), Err(RunError::TooLarge(_))));
    }
}
