//! Retained files sent as they are read, on their own threads: a run's collected
//! outputs and its log.

use std::io::{self, Read, Write};
use std::net::TcpStream;

use barge_machine::{auth, base64, RunLogResponse, RUN_KEEPALIVE_HEADER, RUN_OUTPUT_SHA256_HEADER};

use super::{failure, response_signature_header, write_authenticated_json, STREAM_WRITE_TIMEOUT};
use crate::runs::{RetainedLog, RetainedOutput};

/// Log bytes encoded at a time; a multiple of three, so the pieces of base64
/// join into the whole.
const LOG_CHUNK_BYTES: usize = 48 * 1024;

/// Sends a retained output as a fixed-length body, with its recorded digest.
pub(super) fn stream_output_response(
    mut stream: TcpStream,
    output: RetainedOutput,
    mac: Option<auth::ResponseMac>,
) {
    let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let metadata = format!("{}\n{}", output.bytes, output.sha256);
    let signature = response_signature_header(mac.as_ref(), 200, "run-output", metadata.as_bytes());
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\n{RUN_OUTPUT_SHA256_HEADER}: {}\r\n{signature}Connection: close\r\n\r\n",
        output.bytes, output.sha256
    );
    if stream.write_all(head.as_bytes()).is_err() {
        return;
    }
    let mut file = output.file;
    let _ = io::copy(&mut (&mut file).take(output.bytes), &mut stream);
    let _ = stream.flush();
}

/// Fill `buffer` from `reader`, short only at its end.
pub(super) fn read_full(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

/// Hand `sink` the log as base64, a piece at a time.
fn encode_log(log: &RetainedLog, mut sink: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let mut reader = log.reader();
    let mut buffer = vec![0; LOG_CHUNK_BYTES];
    loop {
        let count = read_full(&mut reader, &mut buffer)?;
        if count == 0 {
            return Ok(());
        }
        sink(base64::encode(&buffer[..count]).as_bytes())?;
    }
}

/// The `barge.run-log-response/1` document around `content_base64`, which is
/// its last field.
fn log_document_ends(log: &RetainedLog) -> Option<(String, &'static str)> {
    let mut prefix = serde_json::to_string(&RunLogResponse::new(log.log.clone(), "")).ok()?;
    prefix.truncate(prefix.strip_suffix("\"}")?.len());
    Some((prefix, "\"}"))
}

/// Answer a log fetch without holding the log in memory: one pass over the file
/// signs the response, a second sends it. Both see the same bytes, since a log
/// is retained only once its writer is done and is never rewritten.
pub(super) fn stream_log_response(
    mut stream: TcpStream,
    log: RetainedLog,
    mac: Option<auth::ResponseMac>,
) {
    let _ = stream.set_write_timeout(Some(STREAM_WRITE_TIMEOUT));
    let Some((prefix, suffix)) = log_document_ends(&log) else {
        let body = failure("internal", "cannot encode a response");
        write_authenticated_json(&mut stream, 500, &body, mac.as_ref());
        return;
    };
    let length = prefix.len() as u64 + log.len().div_ceil(3) * 4 + suffix.len() as u64;
    let mut signature = String::new();
    if let Some(mut signer) = mac.as_ref().and_then(|mac| mac.signer(200, "json/15")) {
        signer.update(prefix.as_bytes());
        if let Err(error) = encode_log(&log, |piece| {
            signer.update(piece);
            Ok(())
        }) {
            let body = failure("internal", format!("cannot read the log: {error}"));
            write_authenticated_json(&mut stream, 500, &body, mac.as_ref());
            return;
        }
        signer.update(suffix.as_bytes());
        signature = format!("{}: {}\r\n", auth::RESPONSE_SIGNATURE, signer.finish());
    }
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {length}\r\n{RUN_KEEPALIVE_HEADER}: 15\r\n{signature}Connection: close\r\n\r\n{prefix}"
    );
    let sent = stream
        .write_all(head.as_bytes())
        .and_then(|()| encode_log(&log, |piece| stream.write_all(piece)))
        .and_then(|()| stream.write_all(suffix.as_bytes()));
    if let Err(error) = sent {
        eprintln!("barged: cannot send a log: {error}");
    }
}
