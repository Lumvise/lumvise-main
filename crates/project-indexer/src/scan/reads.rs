use super::*;
use crate::{ParseStatus, SourceParseInput};
mod content;
use content::FileInspection;

#[cfg(test)]
mod tests;

struct PendingFile {
    file: ScannedFile,
    bytes: Option<Vec<u8>>,
    changed: bool,
}

impl<S: ProjectSource, P: ProjectFileParser> ProjectIndexer<S, P> {
    pub(super) fn prepare_batch(
        &mut self,
        entries: &[SourceEntry],
        scan: &mut PreparedProjectScan,
        resilient: bool,
        invalidated_paths: &BTreeSet<String>,
    ) -> Result<(), ScanError> {
        let mut pending = Vec::new();
        for entry in entries {
            match self.prepare_entry(entry.clone(), scan, invalidated_paths) {
                Ok(Some(file)) => pending.push(file),
                Ok(None) => {}
                Err(error) if resilient => {
                    // It may be readable next time without a new stamp.
                    scan.inventory_digest = None;
                    self.retain_failed(&entry.path, error, scan)
                }
                Err(error) => return Err(error),
            }
        }
        let inputs: Vec<_> = pending
            .iter()
            .filter_map(|pending| {
                pending.bytes.as_ref().map(|bytes| SourceParseInput {
                    path: &pending.file.entry.path,
                    bytes,
                })
            })
            .collect();
        let parsed = if resilient {
            self.parser.parse_batch_results(&inputs)
        } else {
            self.parser
                .parse_batch(&inputs)?
                .into_iter()
                .map(Ok)
                .collect()
        };
        if parsed.len() != inputs.len() {
            return Err(invalid(
                parsed.len().to_string(),
                format!("expected {} ordered parser results", inputs.len()),
            ));
        }
        scan.metrics.files_parsed += parsed
            .iter()
            .filter(|result| {
                result
                    .as_ref()
                    .is_ok_and(|file| !resilient || file.conversion_error.is_none())
            })
            .count();
        let mut parsed = parsed.into_iter();
        for mut pending in pending {
            if pending.bytes.is_some() {
                match parsed.next().expect("validated parser result count") {
                    Ok(file) if resilient && file.conversion_error.is_some() => {
                        let error = ScanError {
                            path: pending.file.entry.path.clone(),
                            reason: file.conversion_error.unwrap_or_default(),
                        };
                        self.retain_failed(&pending.file.entry.path, error, scan);
                        continue;
                    }
                    Ok(file) => pending.file.parsed = Arc::new(file),
                    Err(error) => {
                        self.retain_failed(&pending.file.entry.path, error, scan);
                        continue;
                    }
                }
            }
            scan.retain(Arc::new(pending.file), pending.changed);
        }
        Ok(())
    }

    fn retain_failed(&self, path: &str, error: ScanError, scan: &mut PreparedProjectScan) {
        scan.failures.push(ScanError {
            path: path.into(),
            reason: error.reason,
        });
        if let Some(previous) = self.files.get(path) {
            scan.retain(Arc::clone(previous), false);
        }
    }

    fn prepare_entry(
        &mut self,
        entry: SourceEntry,
        scan: &mut PreparedProjectScan,
        invalidated_paths: &BTreeSet<String>,
    ) -> Result<Option<PendingFile>, ScanError> {
        let old = self.files.get(&entry.path).cloned();
        let invalidated = invalidated_paths.contains(&entry.path);
        if !invalidated {
            if let Some(old) = old.as_ref().filter(|old| freshness_matches(old, &entry)) {
                if scan.full_snapshot {
                    scan.retain(Arc::clone(old), true);
                }
                return Ok(None);
            }
        }
        let known = (!invalidated).then(|| self.binary_files.recall(&entry));
        let (file, bytes) = if let Some(file) = known.flatten() {
            (file, None)
        } else {
            let read = self.read_entry(entry, old.as_deref(), &mut scan.metrics)?;
            self.binary_files_changed |= self.binary_files.remember(&read.0);
            read
        };
        let changed = invalidated
            || old.is_none_or(|old| old.entry.kind != file.entry.kind || old.digest != file.digest);
        Ok(Some(PendingFile {
            file,
            bytes,
            changed,
        }))
    }

    fn read_entry(
        &self,
        mut entry: SourceEntry,
        old: Option<&ScannedFile>,
        metrics: &mut ScanMetrics,
    ) -> Result<(ScannedFile, Option<Vec<u8>>), ScanError> {
        if entry.kind == SourceKind::Directory {
            return Ok((scanned_directory(entry), None));
        }
        let read = self.inspect_entry(&mut entry)?;
        metrics.files_read += 1;
        metrics.bytes_read += read.byte_len as usize;
        let cached =
            old.filter(|old| old.entry.kind == SourceKind::File && old.digest == read.digest);
        let file = ScannedFile {
            entry,
            digest: read.digest,
            fingerprint: Some(read.fingerprint),
            byte_len: read.byte_len,
            parsed: cached_parse(cached, read.status),
        };
        Ok((file, if cached.is_none() { read.bytes } else { None }))
    }

    fn inspect_entry(&self, entry: &mut SourceEntry) -> Result<FileInspection, ScanError> {
        let mut inspected = None;
        entry.stamp = self.source.with_file_reader(&entry.path, &mut |reader| {
            inspected = Some(FileInspection::read(&entry.path, reader)?);
            Ok(())
        })?;
        inspected.ok_or_else(|| invalid(&entry.path, "expected completed source read visitor"))
    }
}

fn scanned_directory(entry: SourceEntry) -> ScannedFile {
    ScannedFile {
        entry,
        digest: [0; 32],
        fingerprint: None,
        byte_len: 0,
        parsed: Arc::new(ParsedFile::default()),
    }
}

fn cached_parse(cached: Option<&ScannedFile>, status: ParseStatus) -> Arc<ParsedFile> {
    cached
        .map(|old| Arc::clone(&old.parsed))
        .unwrap_or_else(|| {
            Arc::new(ParsedFile {
                status,
                ..ParsedFile::default()
            })
        })
}
