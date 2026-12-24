//! The open graph plus a compact equality index over its near-unique text properties.
//!
//! Grafeo keeps a used property index entirely in RAM, one string and one hash set per
//! distinct value (about 750 bytes a row for `revision_row_key`), and never releases the
//! columns it read to build one. For properties whose values are almost all distinct this
//! module keeps 16 bytes a row instead: a hash of the property and value, and the node id.
//! Every hit is checked against the committed value, so a stale or colliding entry is
//! never returned.

use super::graph_reads::read_in_chunks;
use crate::{DbError, Result};
use grafeo::{Config, GrafeoDB, NodeId, Value};
use std::collections::{BTreeSet, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Deref;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{PoisonError, RwLock, RwLockWriteGuard};

#[cfg(test)]
mod tests;

/// Properties looked up here; `configure_semantic_indexes` must not also index them in Grafeo.
const COMPACT_PROPERTIES: [&str; 11] = [
    "revision_row_key",
    "revision_record_identity",
    "revision_membership_identity",
    "revision_membership_connection",
    "revision_connection_source",
    "revision_containment_target",
    "revision_link_older",
    "revision_link_identity",
    "semantic_element_id",
    "parent_element_id",
    "content_fingerprint",
];

const SCAN_CHUNK: usize = 16_384;
const SCAN_THREADS: usize = 8;

/// `(hash of property and value, node id)`.
type Entries = BTreeSet<(u64, u64)>;

/// Every graph read and write goes through this handle; it dereferences to the database.
pub(crate) struct IndexedGraph {
    database: GrafeoDB,
    /// `None` until the first lookup needs it, and after a commit it could not follow.
    entries: RwLock<Option<Entries>>,
}

impl Deref for IndexedGraph {
    type Target = GrafeoDB;

    fn deref(&self) -> &GrafeoDB {
        &self.database
    }
}

/// Entries read from a graph file before its long-lived handle opens.
pub(crate) struct ScannedEntries {
    database_id: Option<u128>,
    entries: Option<Entries>,
}

impl ScannedEntries {
    /// Reads the file through a handle of its own: Grafeo frees the columns this scan
    /// loads (over 1 GB) only when the handle that loaded them closes.
    pub(crate) fn read(path: &Path) -> Result<Self> {
        let database = GrafeoDB::with_config(Config::read_only(path).without_max_property_size())
            .map_err(graph_error)?;
        let entries = scan(&database).map_err(graph_error)?;
        let scanned = Self {
            database_id: database_id(&database),
            entries: Some(entries),
        };
        database.close().map_err(graph_error)?;
        Ok(scanned)
    }
}

impl From<GrafeoDB> for IndexedGraph {
    fn from(database: GrafeoDB) -> Self {
        Self::with_scanned(database, None)
    }
}

impl IndexedGraph {
    /// Adopts `scanned` when `database` is still the file it was read from; startup
    /// compaction replaces that file with a new database.
    pub(crate) fn with_scanned(database: GrafeoDB, scanned: Option<ScannedEntries>) -> Self {
        let entries = scanned
            .filter(|scanned| scanned.database_id == database_id(&database))
            .and_then(|scanned| scanned.entries);
        Self {
            database,
            entries: RwLock::new(entries),
        }
    }

    /// Closes the file, which frees everything Grafeo loaded, and keeps only the entries.
    pub(super) fn close_for_reopen(self) -> Result<ScannedEntries> {
        let database_id = database_id(&self.database);
        self.database.close().map_err(graph_error)?;
        Ok(ScannedEntries {
            database_id,
            entries: self
                .entries
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner),
        })
    }

    /// Committed nodes whose `property` equals `value`; replaces the Grafeo lookup of the same name.
    pub(crate) fn find_nodes_by_property(
        &self,
        property: &str,
        value: &Value,
    ) -> grafeo::Result<Vec<NodeId>> {
        let (true, Some(text)) = (COMPACT_PROPERTIES.contains(&property), value.as_str()) else {
            return self.database.find_nodes_by_property(property, value);
        };
        let ids = self.candidates(entry_hash(property, text))?;
        if ids.is_empty() {
            return Ok(ids);
        }
        let snapshot = self.database.snapshot()?;
        let view = snapshot.view();
        let key = property.into();
        let stored = read_in_chunks(&ids, |chunk| {
            snapshot.node_property_batch(chunk, &key, view)
        })?;
        let mut found = Vec::with_capacity(ids.len());
        for (id, stored) in ids.into_iter().zip(stored) {
            if stored.as_ref() == Some(value) && snapshot.is_node_visible(id, view)? {
                found.push(id);
            }
        }
        Ok(found)
    }

    fn candidates(&self, hash: u64) -> grafeo::Result<Vec<NodeId>> {
        let select = |entries: &Entries| {
            entries
                .range((hash, 0)..=(hash, u64::MAX))
                .map(|(_, id)| NodeId(*id))
                .collect()
        };
        if let Some(entries) = &*self.entries.read().unwrap_or_else(PoisonError::into_inner) {
            return Ok(select(entries));
        }
        // Holding the write lock keeps commits out, so the scan misses none.
        let mut entries = self.lock_entries();
        if entries.is_none() {
            *entries = Some(scan(&self.database)?);
        }
        Ok(entries.as_ref().map(select).unwrap_or_default())
    }

    fn lock_entries(&self) -> RwLockWriteGuard<'_, Option<Entries>> {
        self.entries.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs `commit` with lookups held off, then adds the entries of the nodes it changed.
    /// `commit` also says whether its outcome is known; an unknown one drops the index.
    pub(super) fn commit_indexed<R>(
        &self,
        touched: &HashSet<u64>,
        commit: impl FnOnce() -> (R, bool),
    ) -> R {
        let mut entries = self.lock_entries();
        let (result, known) = commit();
        // shortcut: entries of replaced values and deleted nodes stay until the next start
        // (16 bytes each, never returned); remove them if a long run ever makes that count.
        let followed = known
            && entries.as_mut().is_none_or(|entries| {
                let ids = touched.iter().map(|id| NodeId(*id)).collect::<Vec<_>>();
                read_touched(&self.database, &ids).is_ok_and(|added| {
                    entries.extend(added);
                    true
                })
            });
        if !followed {
            *entries = None;
        }
        result
    }
}

fn entry_hash(property: &str, text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    (property, text).hash(&mut hasher);
    hasher.finish()
}

fn read_touched(database: &GrafeoDB, ids: &[NodeId]) -> grafeo::Result<Vec<(u64, u64)>> {
    let snapshot = database.snapshot()?;
    let keys = COMPACT_PROPERTIES.map(Into::into);
    let rows = read_in_chunks(ids, |chunk| {
        snapshot.node_properties_selective_batch(chunk, &keys, snapshot.view())
    })?;
    let mut entries = Vec::new();
    for (id, row) in ids.iter().zip(rows) {
        for property in COMPACT_PROPERTIES {
            if let Some(text) = row.get(property).and_then(Value::as_str) {
                entries.push((entry_hash(property, text), id.0));
            }
        }
    }
    Ok(entries)
}

/// Reads one property of one id range per step, on a few threads.
fn scan(database: &GrafeoDB) -> grafeo::Result<Entries> {
    let snapshot = database.snapshot()?;
    let ids = snapshot.node_ids(snapshot.view())?;
    let chunks = ids.chunks(SCAN_CHUNK).collect::<Vec<_>>();
    let next = AtomicUsize::new(0);
    let worker = || -> grafeo::Result<Vec<(u64, u64)>> {
        let mut entries = Vec::new();
        loop {
            let step = next.fetch_add(1, Ordering::Relaxed);
            let Some(property) = COMPACT_PROPERTIES.get(step / chunks.len().max(1)) else {
                return Ok(entries);
            };
            let Some(chunk) = chunks.get(step % chunks.len().max(1)) else {
                return Ok(entries);
            };
            let key = (*property).into();
            let values = read_in_chunks(chunk, |part| {
                snapshot.node_property_batch(part, &key, snapshot.view())
            })?;
            for (id, value) in chunk.iter().zip(values) {
                if let Some(text) = value.as_ref().and_then(Value::as_str) {
                    entries.push((entry_hash(property, text), id.0));
                }
            }
        }
    };
    let mut all = Vec::new();
    std::thread::scope(|scope| {
        let threads = (0..SCAN_THREADS.min(chunks.len()))
            .map(|_| scope.spawn(worker))
            .collect::<Vec<_>>();
        for thread in threads {
            all.extend(
                thread
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
            );
        }
        Ok::<_, grafeo::Error>(())
    })?;
    Ok(all.into_iter().collect())
}

fn database_id(database: &GrafeoDB) -> Option<u128> {
    database.file_manager().map(|file| file.database_id())
}

fn graph_error(error: grafeo::Error) -> DbError {
    DbError::Grafeo(error.to_string())
}
