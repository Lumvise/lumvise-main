//! What earlier scans learned about binary files. No parser reads those, so an unchanged
//! file needs no second read, not even after a restart.
use super::*;
use crate::{ParseStatus, SourceFingerprint, is_document_path};
use serde::{Deserialize, Serialize};

/// Reusable facts by path. Example: save `indexer.changed_binary_files()` after a scan and
/// give it to `restore_binary_files` when the next app start scans the same folder.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BinaryFiles(BTreeMap<String, BinaryFile>);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct BinaryFile {
    stamp: Vec<u8>,
    digest: [u8; 32],
    byte_len: u64,
    fingerprint: String,
    algorithm: String,
}

impl BinaryFiles {
    /// Another build may convert a document type that was binary before, or fingerprint with
    /// a renamed algorithm; both need the content again.
    pub(super) fn recall(&self, entry: &SourceEntry) -> Option<ScannedFile> {
        let known = self.0.get(&entry.path)?;
        if entry.kind != SourceKind::File
            || entry.stamp.as_ref()?.0 != known.stamp
            || is_document_path(&entry.path)
        {
            return None;
        }
        Some(ScannedFile {
            entry: entry.clone(),
            digest: known.digest,
            fingerprint: Some(SourceFingerprint::restore(
                &known.fingerprint,
                &known.algorithm,
            )?),
            byte_len: known.byte_len,
            parsed: Arc::new(ParsedFile {
                status: ParseStatus::Binary,
                ..ParsedFile::default()
            }),
        })
    }

    /// Returns whether anything changed.
    pub(super) fn remember(&mut self, file: &ScannedFile) -> bool {
        let known = match (&file.entry.stamp, &file.fingerprint) {
            (Some(stamp), Some(fingerprint)) if file.parsed.status == ParseStatus::Binary => {
                BinaryFile {
                    stamp: stamp.0.clone(),
                    digest: file.digest,
                    byte_len: file.byte_len,
                    fingerprint: fingerprint.encoded.clone(),
                    algorithm: fingerprint.algorithm.into(),
                }
            }
            _ => return self.0.remove(&file.entry.path).is_some(),
        };
        self.0.insert(file.entry.path.clone(), known.clone()) != Some(known)
    }

    /// Returns whether anything changed.
    pub(super) fn retain_listed(&mut self, entries: &[SourceEntry]) -> bool {
        let before = self.0.len();
        let listed: BTreeSet<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
        self.0.retain(|path, _| listed.contains(path.as_str()));
        self.0.len() != before
    }
}
