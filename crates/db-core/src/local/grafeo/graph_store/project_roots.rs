//! Owns the revision-scoped ProjectRoots cache. Call `GraphState::project_roots`;
//! snapshot scanning and cache state remain private to the graph store.

use super::GraphState;
use crate::Result;
use crate::local::grafeo::committed_columns::CommittedPropertyRows;
use crate::local::grafeo::graph_reads::{CommittedGraph, GrafeoResult, read_in_chunks};
use grafeo::Value as GrafeoValue;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

impl GraphState {
    /// Reuses active roots until the graph changes, including rolled-back writes.
    /// For example, repeated ProjectRoots operations scan only on the first read.
    pub(crate) fn project_roots(&self) -> Result<Vec<String>> {
        // Held, so the loaded data is not released meanwhile.
        let _graph = self.snapshot()?;
        // Keep revision and snapshot aligned without changing roots' visibility after SQL failure.
        let _reader = self.graph_gate.read().unwrap_or_else(|p| p.into_inner());
        let revision = self.revision.load(Ordering::Acquire);
        let mut cache = self
            .project_roots_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some((cached_revision, roots)) = cache.as_ref()
            && *cached_revision == revision
        {
            return Ok(roots.clone());
        }
        let roots = self.scan_project_roots()?;
        *cache = Some((revision, roots.clone()));
        Ok(roots)
    }

    fn scan_project_roots(&self) -> Result<Vec<String>> {
        let snapshot = self.opened().committed_snapshot()?;
        let view = snapshot.view();
        let element_ids = snapshot.nodes_by_label("SemanticElement", view).db()?;
        #[cfg(test)]
        self.work
            .project_root_nodes_scanned
            .fetch_add(element_ids.len(), Ordering::Relaxed);
        let project_roots = read_in_chunks(&element_ids, |chunk| {
            snapshot.node_property_batch(chunk, &"project_root".into(), view)
        })
        .db()?
        .committed_nodes(&snapshot, &element_ids)?;
        let active = read_in_chunks(&element_ids, |chunk| {
            snapshot.node_property_batch(chunk, &"active".into(), view)
        })
        .db()?
        .committed_nodes(&snapshot, &element_ids)?;
        Ok(collect_active_project_roots(project_roots, active))
    }
}

fn collect_active_project_roots(
    project_roots: Vec<Option<GrafeoValue>>,
    active: Vec<Option<GrafeoValue>>,
) -> Vec<String> {
    project_roots
        .into_iter()
        .zip(active)
        .filter_map(active_project_root)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn active_project_root(
    (project_root, active): (Option<GrafeoValue>, Option<GrafeoValue>),
) -> Option<String> {
    if active != Some(GrafeoValue::Bool(true)) {
        return None;
    }
    let Some(GrafeoValue::String(project_root)) = project_root else {
        return None;
    };
    (!project_root.trim().is_empty()).then(|| project_root.to_string())
}

#[cfg(test)]
mod tests;
