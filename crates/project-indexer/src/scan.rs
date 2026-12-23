use crate::ReferenceFileUpdate;
use crate::references::ReferenceIndex;
use crate::source::{invalid, validate_path};
use crate::{
    ParsedFile, ProjectFileParser, ProjectSource, ScanError, ScanScope, SourceEntry, SourceKind,
};
mod binary_files;
mod reads;
mod recovery;
pub use binary_files::BinaryFiles;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Work counters from the actual scan. Example: an unchanged scan has zero reads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanMetrics {
    /// Accepted inventory entries inspected.
    pub entries_inspected: usize,
    /// File bodies read once for freshness and parsing.
    pub files_read: usize,
    /// Changed file bodies passed to the language parser.
    pub files_parsed: usize,
    /// Bytes read from source files.
    pub bytes_read: usize,
    /// Files whose references were reconsidered, including cached unchanged callers.
    pub reference_files_resolved: usize,
}

/// One cached file or directory selected for publication.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScannedFile {
    /// Inventory metadata corresponding to the parsed content.
    pub entry: SourceEntry,
    /// Exact content digest; directories have an all-zero digest.
    pub digest: [u8; 32],
    /// Existing semantic matching format, computed from the same stable file read.
    pub fingerprint: Option<crate::SourceFingerprint>,
    /// Number of bytes in the stable source read; zero for directories.
    pub byte_len: u64,
    /// Reusable language structure; no database records are cached here.
    pub parsed: Arc<ParsedFile>,
}

/// Prepared work remains separate from acknowledged state. Drop it after failed
/// publication; the next prepare will still include the unpublished changes.
pub struct PreparedProjectScan {
    owner: Arc<()>,
    generation: u64,
    replacements: BTreeMap<String, Arc<ScannedFile>>,
    changed: BTreeSet<String>,
    removed: BTreeSet<String>,
    metrics: ScanMetrics,
    reference_updates: BTreeMap<String, ReferenceFileUpdate>,
    full_snapshot: bool,
    failures: Vec<ScanError>,
    // Lossy inventory diagnostics have no source identity and cannot become cached deletions.
    inventory_failure_count: usize,
    inventory_digest: Option<[u8; 32]>,
}

impl PreparedProjectScan {
    fn new(
        owner: &Arc<()>,
        generation: u64,
        removed: BTreeSet<String>,
        inspected: usize,
        full_snapshot: bool,
    ) -> Self {
        Self {
            owner: Arc::clone(owner),
            generation,
            full_snapshot,
            failures: Vec::new(),
            inventory_failure_count: 0,
            inventory_digest: None,
            removed,
            replacements: BTreeMap::new(),
            reference_updates: BTreeMap::new(),
            changed: BTreeSet::new(),
            metrics: ScanMetrics {
                entries_inspected: inspected,
                ..ScanMetrics::default()
            },
        }
    }

    fn retain(&mut self, file: Arc<ScannedFile>, changed: bool) {
        if changed || self.full_snapshot {
            self.changed.insert(file.entry.path.clone());
        }
        self.replacements.insert(file.entry.path.clone(), file);
    }

    /// Whether this preparation establishes the complete project baseline, including
    /// an empty project. Example: publish it with the existing full-snapshot operation.
    pub fn is_full_snapshot(&self) -> bool {
        self.full_snapshot
    }

    /// Returns changed records only. Example: publish these before `commit(scan)`.
    pub fn changed_files(&self) -> impl Iterator<Item = &ScannedFile> {
        self.changed
            .iter()
            .map(|path| self.replacements[path].as_ref())
    }
    /// Returns deletions within the requested scope, ready for partition publication.
    pub fn removed_paths(&self) -> impl Iterator<Item = &str> {
        self.removed.iter().map(String::as_str)
    }
    /// Complete reference replacements for changed files and affected cached callers.
    /// Example: publish these alongside `changed_files` before acknowledging the scan.
    pub fn reference_updates(&self) -> impl Iterator<Item = &ReferenceFileUpdate> {
        self.reference_updates.values()
    }
    /// Returns measured I/O and parser work. Example: assert `files_read == 1`.
    pub fn metrics(&self) -> &ScanMetrics {
        &self.metrics
    }

    /// File failures whose previous acknowledged content was retained, plus
    /// diagnostics for skipped entries without a representable source identity.
    /// Example: show `scan.failures()` alongside an otherwise accepted import.
    pub fn failures(&self) -> &[ScanError] {
        &self.failures
    }
    /// Identity of the complete file listing this scan started from; see
    /// [`ProjectIndexer::inventory_digest`]. `None` after a partial scan or a read error.
    pub fn inventory_digest(&self) -> Option<[u8; 32]> {
        self.inventory_digest
    }
    /// Indicates whether semantic publication is necessary; metadata-only changes
    /// may still be acknowledged to avoid rereading unchanged content next time.
    pub fn needs_publication(&self) -> bool {
        self.full_snapshot || !self.changed.is_empty() || !self.removed.is_empty()
    }
}

/// One project's acknowledged scan state. Source and parser are injected, with no
/// process globals or database access. Example: `ProjectIndexer::new(source, parser)`.
pub struct ProjectIndexer<S, P> {
    owner: Arc<()>,
    source: S,
    parser: P,
    generation: u64,
    files: BTreeMap<String, Arc<ScannedFile>>,
    unparsed_paths: BTreeSet<String>,
    references: ReferenceIndex,
    snapshot_acknowledged: bool,
    binary_files: BinaryFiles,
    binary_files_changed: bool,
}

impl<S: ProjectSource, P: ProjectFileParser> ProjectIndexer<S, P> {
    /// Creates empty acknowledged state for one project.
    pub fn new(source: S, parser: P) -> Self {
        Self {
            owner: Arc::new(()),
            source,
            parser,
            generation: 0,
            files: BTreeMap::new(),
            unparsed_paths: BTreeSet::new(),
            references: ReferenceIndex::default(),
            snapshot_acknowledged: false,
            binary_files: BinaryFiles::default(),
            binary_files_changed: false,
        }
    }

    /// Prepares a delta without acknowledging it. Explicit paths avoid inventory
    /// of unrelated files; callers publish and then call `commit` on success.
    pub fn prepare(&mut self, scope: ScanScope) -> Result<PreparedProjectScan, ScanError> {
        self.prepare_scan(scope, false, |_| Ok(()))
    }

    /// Whether a complete inventory was acknowledged, including observed file failures.
    /// Example: use a full scan until `indexer.has_inventory_baseline()` is true.
    pub fn has_inventory_baseline(&self) -> bool {
        self.snapshot_acknowledged
    }

    /// Lets the next scan skip binary files whose stamp is still the same.
    /// Example: restore what `changed_binary_files` returned before the app closed.
    pub fn restore_binary_files(&mut self, files: BinaryFiles) {
        self.binary_files = files;
        self.binary_files_changed = false;
    }

    /// The binary files known now, or `None` when nothing changed since the last call.
    pub fn changed_binary_files(&mut self) -> Option<BinaryFiles> {
        std::mem::take(&mut self.binary_files_changed).then(|| self.binary_files.clone())
    }

    /// Lists the project without reading any file. An equal digest means that no accepted
    /// path, file stamp or listing failure changed; `None` means the source has no stamps.
    /// Example: skip a cold scan when it equals the last settled scan's digest.
    pub fn inventory_digest(&self) -> Result<Option<[u8; 32]>, ScanError> {
        let (entries, failures) = self.source.inventory_with_failures(&ScanScope::Full)?;
        Ok(digest_inventory(&entries, &failures))
    }

    /// Prepares healthy files while retaining failed files' acknowledged content.
    /// Inventory failures still abort because an incomplete listing cannot prove deletions.
    /// Example: `indexer.prepare_resilient(scope, |_| Ok(()))?`.
    pub fn prepare_resilient(
        &mut self,
        scope: ScanScope,
        progress: impl Fn(&ScanMetrics) -> Result<(), ScanError>,
    ) -> Result<PreparedProjectScan, ScanError> {
        self.prepare_scan(scope, true, progress)
    }

    fn prepare_scan(
        &mut self,
        scope: ScanScope,
        resilient: bool,
        progress: impl Fn(&ScanMetrics) -> Result<(), ScanError>,
    ) -> Result<PreparedProjectScan, ScanError> {
        self.prepare_scan_with_invalidations(scope, &BTreeSet::new(), resilient, progress)
    }

    fn prepare_scan_invalidating(
        &mut self,
        scope: ScanScope,
        invalidated_paths: &BTreeSet<String>,
        progress: impl Fn(&ScanMetrics) -> Result<(), ScanError>,
    ) -> Result<PreparedProjectScan, ScanError> {
        self.prepare_scan_with_invalidations(scope, invalidated_paths, true, progress)
    }

    fn prepare_scan_with_invalidations(
        &mut self,
        scope: ScanScope,
        invalidated_paths: &BTreeSet<String>,
        resilient: bool,
        progress: impl Fn(&ScanMetrics) -> Result<(), ScanError>,
    ) -> Result<PreparedProjectScan, ScanError> {
        let scope = scope_with_invalidations(scope, invalidated_paths)?;
        self.prepare_inventoried_scope(scope, invalidated_paths, resilient, progress)
    }

    fn prepare_inventoried_scope(
        &mut self,
        scope: ScanScope,
        invalidated_paths: &BTreeSet<String>,
        resilient: bool,
        progress: impl Fn(&ScanMetrics) -> Result<(), ScanError>,
    ) -> Result<PreparedProjectScan, ScanError> {
        let (entries, failures) = self.source.inventory_with_failures(&scope)?;
        let mut scan = self.new_prepared_scan(&entries, &scope)?;
        scan.inventory_failure_count = failures.len();
        if matches!(scope, ScanScope::Full) {
            scan.inventory_digest = digest_inventory(&entries, &failures);
            self.binary_files_changed |= self.binary_files.retain_listed(&entries);
        }
        scan.failures = failures;
        self.prepare_entries(&entries, &mut scan, invalidated_paths, resilient, progress)?;
        self.prepare_references(&mut scan);
        Ok(scan)
    }

    fn new_prepared_scan(
        &self,
        entries: &[SourceEntry],
        scope: &ScanScope,
    ) -> Result<PreparedProjectScan, ScanError> {
        let present = validate_inventory(entries, scope)?;
        let removed = self.removed_in_scope(scope, &present);
        let full_snapshot = matches!(scope, ScanScope::Full) && !self.snapshot_acknowledged;
        Ok(PreparedProjectScan::new(
            &self.owner,
            self.generation,
            removed,
            entries.len(),
            full_snapshot,
        ))
    }

    fn prepare_entries(
        &mut self,
        entries: &[SourceEntry],
        scan: &mut PreparedProjectScan,
        invalidated_paths: &BTreeSet<String>,
        resilient: bool,
        progress: impl Fn(&ScanMetrics) -> Result<(), ScanError>,
    ) -> Result<(), ScanError> {
        for batch in entries.chunks(self.parser.batch_size().get()) {
            progress(&scan.metrics)?;
            self.prepare_batch(batch, scan, resilient, invalidated_paths)?;
        }
        progress(&scan.metrics)?;
        Ok(())
    }

    fn prepare_references(&self, scan: &mut PreparedProjectScan) {
        scan.reference_updates = self.references.prepare(
            &self.files,
            &scan.replacements,
            &scan.changed,
            &scan.removed,
        );
        scan.metrics.reference_files_resolved = scan.reference_updates.len();
    }

    /// Advances only acknowledged source state. A stale preparation cannot overwrite
    /// a newer publication. Example: call after the semantic ingest succeeds.
    pub fn commit(&mut self, scan: PreparedProjectScan) -> Result<(), ScanError> {
        self.validate_preparation(&scan)?;
        self.generation = self.generation.checked_add(1).ok_or_else(|| {
            invalid(
                self.generation.to_string(),
                "expected incrementable scan generation",
            )
        })?;
        self.commit_references(&scan);
        self.commit_unparsed_paths(&scan);
        self.snapshot_acknowledged |= scan.full_snapshot;
        for path in scan.removed {
            self.files.remove(&path);
        }
        self.files.extend(scan.replacements);
        Ok(())
    }

    fn commit_unparsed_paths(&mut self, scan: &PreparedProjectScan) {
        for path in scan.replacements.keys().chain(&scan.removed) {
            self.unparsed_paths.remove(path);
        }
        // Cold failures have no parsed cache entry, but later deletion must still be published.
        for failure in scan.failures.iter().skip(scan.inventory_failure_count) {
            if !self.files.contains_key(&failure.path) {
                self.unparsed_paths.insert(failure.path.clone());
            }
        }
    }

    fn commit_references(&mut self, scan: &PreparedProjectScan) {
        for path in scan.changed.union(&scan.removed) {
            if let Some(file) = self.files.get(path) {
                self.references.remove(file);
            }
        }
        for path in &scan.changed {
            self.references.insert(&scan.replacements[path]);
        }
    }

    fn validate_preparation(&self, scan: &PreparedProjectScan) -> Result<(), ScanError> {
        if !Arc::ptr_eq(&scan.owner, &self.owner) {
            return Err(invalid(
                "foreign scan",
                "expected preparation from this project indexer",
            ));
        }
        if scan.generation != self.generation {
            return Err(invalid(
                scan.generation.to_string(),
                format!("expected current scan generation {}", self.generation),
            ));
        }
        Ok(())
    }

    fn removed_in_scope(&self, scope: &ScanScope, present: &BTreeSet<String>) -> BTreeSet<String> {
        let candidates: BTreeSet<&String> = match scope {
            ScanScope::Full => self.files.keys().chain(&self.unparsed_paths).collect(),
            ScanScope::Paths(paths) => paths
                .iter()
                .flat_map(|path| self.cached_paths_under(path))
                .chain(
                    self.unparsed_paths
                        .iter()
                        .filter(|path| paths.iter().any(|prefix| under(path, prefix))),
                )
                .collect(),
        };
        candidates
            .into_iter()
            .filter(|path| !present.contains(*path))
            .cloned()
            .collect()
    }

    fn cached_paths_under<'a>(&'a self, path: &str) -> impl Iterator<Item = &'a String> {
        let prefix = format!("{path}/");
        self.files
            .get_key_value(path)
            .map(|(key, _)| key)
            .into_iter()
            .chain(
                self.files
                    .range(prefix.clone()..)
                    .take_while(move |(key, _)| key.starts_with(&prefix))
                    .map(|(key, _)| key),
            )
    }
}

/// Directory stamps are left out: ignored files change them too.
/// shortcut: trusts file stamps, so a same-size edit within one clock tick of the scan is
/// missed; skip very recent stamps if volumes with whole-second times matter.
fn digest_inventory(entries: &[SourceEntry], failures: &[ScanError]) -> Option<[u8; 32]> {
    let mut digest = Sha256::new();
    let mut add = |bytes: &[u8]| {
        digest.update((bytes.len() as u64).to_le_bytes());
        digest.update(bytes);
    };
    for entry in entries {
        add(entry.path.as_bytes());
        match entry.kind {
            SourceKind::Directory => add(b""),
            SourceKind::File => add(&entry.stamp.as_ref()?.0),
        }
    }
    for failure in failures {
        add(failure.path.as_bytes());
        add(failure.reason.as_bytes());
    }
    Some(digest.finalize().into())
}

fn freshness_matches(old: &ScannedFile, entry: &SourceEntry) -> bool {
    old.entry.kind == entry.kind
        && (entry.kind == SourceKind::Directory
            || entry
                .stamp
                .as_ref()
                .is_some_and(|stamp| old.entry.stamp.as_ref() == Some(stamp)))
}

fn validate_scope(scope: &ScanScope) -> Result<(), ScanError> {
    if let ScanScope::Paths(paths) = scope {
        if paths.is_empty() {
            return Err(invalid(
                "[]",
                "expected one or more changed paths, or Full scope",
            ));
        }
        for path in paths {
            validate_path(path)?;
        }
    }
    Ok(())
}

fn scope_with_invalidations(
    scope: ScanScope,
    invalidated_paths: &BTreeSet<String>,
) -> Result<ScanScope, ScanError> {
    validate_scope(&scope)?;
    for path in invalidated_paths {
        validate_path(path)?;
    }
    Ok(if invalidated_paths.is_empty() {
        expand_ignore_changes(scope)
    } else {
        ScanScope::Full
    })
}

fn validate_inventory(
    entries: &[SourceEntry],
    scope: &ScanScope,
) -> Result<BTreeSet<String>, ScanError> {
    let mut paths = BTreeSet::new();
    for entry in entries {
        validate_path(&entry.path)?;
        if !paths.insert(entry.path.clone()) {
            return Err(invalid(
                &entry.path,
                "expected one inventory entry per path",
            ));
        }
        if !entry_allowed(entry, scope) {
            return Err(invalid(
                &entry.path,
                "expected entry within requested paths or a directory ancestor",
            ));
        }
    }
    Ok(paths)
}

fn entry_allowed(entry: &SourceEntry, scope: &ScanScope) -> bool {
    let ScanScope::Paths(paths) = scope else {
        return true;
    };
    paths.iter().any(|path| {
        under(&entry.path, path)
            || (entry.kind == SourceKind::Directory && under(path, &entry.path))
    })
}

fn under(path: &str, parent: &str) -> bool {
    path == parent
        || path
            .strip_prefix(parent)
            .is_some_and(|tail| tail.starts_with('/'))
}

fn expand_ignore_changes(scope: ScanScope) -> ScanScope {
    let ScanScope::Paths(paths) = scope else {
        return scope;
    };
    let mut expanded = BTreeSet::new();
    for path in paths {
        if matches!(path.rsplit('/').next(), Some(".gitignore" | ".lumignore")) {
            let Some((parent, _)) = path.rsplit_once('/') else {
                return ScanScope::Full;
            };
            expanded.insert(parent.to_owned());
        } else {
            expanded.insert(path);
        }
    }
    ScanScope::Paths(expanded.into_iter().collect())
}
