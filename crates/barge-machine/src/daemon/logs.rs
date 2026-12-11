//! Verify signed log frames before returning any of their bytes to a reader.

use std::io::{self, Cursor, Read};

use crate::auth::ResponseMac;

const MAX_FRAME: usize = 1024 * 1024;

pub(super) struct LogReader<R> {
    body: R,
    mac: Option<ResponseMac>,
    frame: Cursor<Vec<u8>>,
    seq: u64,
    finished: bool,
}

impl<R> LogReader<R> {
    pub(super) fn new(body: R, mac: Option<ResponseMac>) -> Self {
        Self {
            body,
            mac,
            frame: Cursor::default(),
            seq: 0,
            finished: false,
        }
    }
}

impl<R: Read> Read for LogReader<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let Some(mac) = &self.mac else {
            return self.body.read(out);
        };
        if self.finished || out.is_empty() {
            return Ok(0);
        }
        let available = self.frame.read(out)?;
        if available != 0 {
            return Ok(available);
        }
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid signed log frame");
        let mut length = [0; 4];
        let mut tag = [0; 64];
        self.body.read_exact(&mut length)?;
        let length = u32::from_be_bytes(length) as usize;
        if length > MAX_FRAME {
            return Err(invalid());
        }
        self.body.read_exact(&mut tag)?;
        let mut bytes = vec![0; length];
        self.body.read_exact(&mut bytes)?;
        let tag = std::str::from_utf8(&tag).map_err(|_| invalid())?;
        if !mac.verify(200, &format!("service-log/{}", self.seq), &bytes, tag) {
            return Err(invalid());
        }
        self.seq += 1;
        self.finished = bytes.is_empty();
        self.frame = Cursor::new(bytes);
        self.frame.read(out)
    }
}
