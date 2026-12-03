//! Owns bounded extraction retention and full-file identity for scan reads.
//! Only `FileInspection::read` is used by the scanner; probing state stays private.

use crate::source::invalid;
use crate::{ParseStatus, ScanError, SourceFileReader, SourceFingerprint, is_document_path};
use sha2::{Digest, Sha256};
use std::io::ErrorKind;

const READ_CHUNK_BYTES: usize = 64 * 1024;
const MAX_EXTRACTION_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct FileInspection {
    pub bytes: Option<Vec<u8>>,
    pub digest: [u8; 32],
    pub fingerprint: SourceFingerprint,
    pub byte_len: u64,
    pub status: ParseStatus,
}

impl FileInspection {
    pub(super) fn read(path: &str, reader: &mut dyn SourceFileReader) -> Result<Self, ScanError> {
        let mut retention = ExtractionRetention::new(is_document_path(path));
        let (digest, byte_len) = hash_and_retain(path, reader, &mut retention)?;
        let (bytes, status) = retention.finish();
        let fingerprint = match &bytes {
            Some(bytes) => SourceFingerprint::file(path, bytes),
            None => SourceFingerprint::from_reader(path, reader, byte_len)?,
        };
        Ok(Self {
            bytes,
            digest,
            fingerprint,
            byte_len,
            status,
        })
    }
}

fn hash_and_retain(
    path: &str,
    reader: &mut dyn SourceFileReader,
    retention: &mut ExtractionRetention,
) -> Result<([u8; 32], u64), ScanError> {
    let mut digest = Sha256::new();
    let mut byte_len = 0;
    let mut chunk = [0; READ_CHUNK_BYTES];
    loop {
        let count = read_chunk(path, reader, &mut chunk)?;
        if count == 0 {
            break;
        }
        digest.update(&chunk[..count]);
        byte_len += count as u64;
        retention.append(&chunk[..count]);
    }
    Ok((digest.finalize().into(), byte_len))
}

fn read_chunk(
    path: &str,
    reader: &mut dyn SourceFileReader,
    chunk: &mut [u8],
) -> Result<usize, ScanError> {
    loop {
        match reader.read(chunk) {
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            result => {
                return result.map_err(|error| {
                    invalid(path, format!("{error}; expected readable project source"))
                });
            }
        }
    }
}

struct ExtractionRetention {
    bytes: Option<Vec<u8>>,
    utf8: Utf8Probe,
    binary: bool,
    document: bool,
}

impl ExtractionRetention {
    fn new(document: bool) -> Self {
        Self {
            bytes: Some(Vec::new()),
            utf8: Utf8Probe::default(),
            binary: false,
            document,
        }
    }

    fn append(&mut self, chunk: &[u8]) {
        self.binary = self.binary || chunk.contains(&0) || !self.utf8.accepts(chunk);
        let Some(bytes) = &mut self.bytes else {
            return;
        };
        if (self.binary && !self.document) || chunk.len() > MAX_EXTRACTION_BYTES - bytes.len() {
            // P4a: drop capacity too, so binary/oversized bodies never survive into read batches.
            self.bytes = None;
            return;
        }
        bytes.extend_from_slice(chunk);
    }

    fn finish(mut self) -> (Option<Vec<u8>>, ParseStatus) {
        self.binary |= self.utf8.pending_len != 0;
        if self.binary && !self.document {
            self.bytes = None;
        }
        let status = if self.binary && !self.document {
            ParseStatus::Binary
        } else {
            ParseStatus::Unsupported
        };
        (self.bytes, status)
    }
}

#[derive(Default)]
struct Utf8Probe {
    pending: [u8; 4],
    pending_len: usize,
}

impl Utf8Probe {
    fn accepts(&mut self, mut bytes: &[u8]) -> bool {
        if !self.complete_pending(&mut bytes) {
            return false;
        }
        match std::str::from_utf8(bytes) {
            Ok(_) => true,
            Err(error) if error.error_len().is_some() => false,
            Err(error) => {
                let pending = &bytes[error.valid_up_to()..];
                self.pending[..pending.len()].copy_from_slice(pending);
                self.pending_len = pending.len();
                true
            }
        }
    }

    fn complete_pending(&mut self, bytes: &mut &[u8]) -> bool {
        while self.pending_len != 0 && !bytes.is_empty() {
            self.pending[self.pending_len] = bytes[0];
            self.pending_len += 1;
            *bytes = &bytes[1..];
            match std::str::from_utf8(&self.pending[..self.pending_len]) {
                Ok(_) => self.pending_len = 0,
                Err(error) if error.error_len().is_some() => return false,
                Err(_) => {}
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn the_extraction_cap_keeps_the_boundary_and_releases_capacity_above_it() {
        let mut retention = ExtractionRetention::new(false);
        for _ in 0..512 {
            retention.append(&[b'a'; 64 * 1024]);
        }
        assert_eq!(retention.bytes.as_ref().unwrap().len(), 32 * 1024 * 1024);
        retention.append(b"a");
        let (bytes, status) = retention.finish();
        assert!(bytes.is_none());
        assert_eq!(status, ParseStatus::Unsupported);
    }

    #[test]
    fn document_inputs_keep_binary_bytes_only_within_the_same_extraction_cap() {
        let bytes = include_bytes!("../../../tests/fixtures/documents/report.docx");
        let read = FileInspection::read("report.docx", &mut Cursor::new(bytes)).unwrap();
        assert_eq!(read.bytes.as_deref(), Some(bytes.as_slice()));
        let mut retention = ExtractionRetention::new(true);
        for _ in 0..512 {
            retention.append(&[0; 64 * 1024]);
        }
        retention.append(b"x");
        let (bytes, status) = retention.finish();
        assert!(bytes.is_none());
        assert_eq!(status, ParseStatus::Unsupported);
    }
}
