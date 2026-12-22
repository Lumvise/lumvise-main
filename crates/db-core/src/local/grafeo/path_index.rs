//! Write-maintained `(project_root, path)` element index. The first path read builds it;
//! every committed element mutation then updates it under the writer gate, so a prefix read
//! selects its elements without scanning the project and never lags the stable graph.

use super::graph_rows::value_string;
use crate::Result;
use crate::domain::graph_views::normalized_path;
use crate::local::grafeo::committed_columns::CommittedPropertyRows;
use crate::local::grafeo::graph_reads::{CommittedGraph, GrafeoResult, read_in_chunks};
use grafeo::{GrafeoDB, NodeId, Snapshot, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

#[cfg(test)]
mod tests;

/// Ids read and indexed per step, so an update holds one chunk of property rows, not all of them.
const BUILD_CHUNK: usize = 4096;

/// `(project_root, path)`; the elements of one path share a single allocation.
type ElementPath = Arc<(String, String)>;

pub(super) struct ElementPathIndex {
    label: &'static str,
    root_property: &'static str,
    path_property: &'static str,
    current_only: bool,
    built: bool,
    keys: BTreeMap<ElementPath, BTreeSet<u64>>,
    /// Keyed by the path with `normalized_path` applied.
    locations: BTreeMap<ElementPath, BTreeSet<u64>>,
    by_node: HashMap<u64, ElementPath>,
}

impl Default for ElementPathIndex {
    fn default() -> Self {
        Self {
            label: "SemanticElement",
            root_property: "project_root",
            path_property: "path",
            current_only: true,
            built: false,
            keys: BTreeMap::new(),
            locations: BTreeMap::new(),
            by_node: HashMap::new(),
        }
    }
}

impl ElementPathIndex {
    pub(super) fn revision_headers() -> Self {
        Self {
            label: "SemanticRevisionRow",
            root_property: "revision_project_root",
            path_property: "revision_record_path",
            current_only: false,
            ..Self::default()
        }
    }
    pub(super) fn is_built(&self) -> bool {
        self.built
    }

    /// Requires the caller's graph lease so the rebuilt index matches the readable graph.
    pub(super) fn rebuild(&mut self, graph: &GrafeoDB) -> Result<()> {
        *self = Self {
            built: true,
            label: self.label,
            root_property: self.root_property,
            path_property: self.path_property,
            current_only: self.current_only,
            ..Self::default()
        };
        let snapshot = graph.committed_snapshot()?;
        let ids = snapshot.nodes_by_label(self.label, snapshot.view()).db()?;
        let updated = self.update(&snapshot, &ids);
        if updated.is_err() {
            self.built = false;
        }
        updated
    }

    /// Requires the writer gate: `touched` were created or changed and `deleted` removed by one commit.
    pub(super) fn apply(
        &mut self,
        graph: &GrafeoDB,
        touched: &HashSet<u64>,
        deleted: &HashSet<u64>,
    ) {
        if !self.built {
            return;
        }
        for id in deleted {
            self.remove(*id);
        }
        let live = touched
            .difference(deleted)
            .map(|id| NodeId(*id))
            .collect::<Vec<_>>();
        // The commit already happened; a failed refresh forces the next read to rebuild.
        // GRAFEO06-REVIEW(21): runs after commit under the writer gate; committed view must include that commit.
        let refreshed = graph
            .committed_snapshot()
            .and_then(|snapshot| self.update(&snapshot, &live));
        if refreshed.is_err() {
            self.built = false;
        }
    }

    pub(super) fn select(&self, project_root: &str, prefix: &str) -> Vec<NodeId> {
        self.keys
            .range::<(String, String), _>(&(project_root.to_owned(), prefix.to_owned())..)
            .take_while(|(key, _)| key.0 == project_root && key.1.starts_with(prefix))
            .flat_map(|(_, ids)| ids.iter().map(|id| NodeId(*id)))
            .collect()
    }

    pub(super) fn select_location(&self, root: &str, path: &str) -> Vec<NodeId> {
        self.locations
            .get(&(root.to_owned(), path.to_owned()))
            .into_iter()
            .flatten()
            .map(|id| NodeId(*id))
            .collect()
    }

    fn update(&mut self, snapshot: &Snapshot, ids: &[NodeId]) -> Result<()> {
        let keys = [self.root_property, self.path_property, "revision_selected"].map(Into::into);
        for batch in ids.chunks(BUILD_CHUNK) {
            let rows = read_in_chunks(batch, |chunk| {
                snapshot.node_properties_selective_batch(chunk, &keys, snapshot.view())
            })
            .db()?
            .committed_nodes(snapshot, batch)?;
            for (id, row) in batch.iter().zip(rows) {
                self.remove(id.0);
                if self.current_only && row.get("revision_selected") == Some(&Value::from(false)) {
                    continue;
                }
                if let (Some(root), Some(path)) = (
                    row.get(self.root_property).and_then(value_string),
                    row.get(self.path_property).and_then(value_string),
                ) {
                    self.insert(id.0, root, path);
                }
            }
        }
        Ok(())
    }

    fn insert(&mut self, id: u64, root: String, path: String) {
        // `entry` keeps the key already stored for an equal path, so repeats share it.
        let entry = self.keys.entry(Arc::new((root, path)));
        let key = entry.key().clone();
        entry.or_default().insert(id);
        let location = match normalized_path(&key.1) {
            normalized if normalized == key.1 => key.clone(),
            normalized => Arc::new((key.0.clone(), normalized.to_owned())),
        };
        self.locations.entry(location).or_default().insert(id);
        self.by_node.insert(id, key);
    }

    fn remove(&mut self, id: u64) {
        let Some(key) = self.by_node.remove(&id) else {
            return;
        };
        let location = (key.0.clone(), normalized_path(&key.1).to_owned());
        for (paths, path) in [(&mut self.keys, &*key), (&mut self.locations, &location)] {
            if let Some(ids) = paths.get_mut(path) {
                ids.remove(&id);
                if ids.is_empty() {
                    paths.remove(path);
                }
            }
        }
    }
}
