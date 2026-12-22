//! Owns project aggregation inside Grafeo; no runtime element tree is materialized.
use super::semantic_storage::SemanticStorage;
use crate::local::grafeo::committed_columns::CommittedPropertyRows;
use crate::local::grafeo::graph_reads::{CommittedGraph, GrafeoResult, read_in_chunks};
use crate::local::grafeo::indexed_graph::IndexedGraph;
use crate::{DbError, Result, SemanticResult};
use grafeo::Value;
use std::collections::BTreeMap;

impl SemanticStorage<'_> {
    pub(crate) fn project_element_counts(&self, project_root: &str) -> Result<SemanticResult> {
        crate::local::sql::validation::require_non_empty(project_root, "non-empty project root")?;
        self.graph.stable_read(|graph| {
            self.check_active()?;
            let (commit_version, published_at) = self.latest_graph_publication()?;
            let elements_by_kind = count_project_kinds(graph, project_root)?;
            self.check_active()?;
            Ok(SemanticResult::ProjectElementCounts {
                commit_version,
                published_at,
                total_elements: elements_by_kind.values().sum(),
                elements_by_kind,
            })
        })
    }
}

fn count_project_kinds(
    graph: &IndexedGraph,
    project_root: &str,
) -> Result<BTreeMap<String, usize>> {
    // Grafeo 0.5.42's GQL equality planner hydrates whole nodes for visibility checks.
    // The publication lease permits its indexed, selective column API without that cost.
    let ids = super::graph_rows::node_ids_by_label_and_property(
        graph,
        "SemanticElement",
        "project_root",
        project_root,
    )?;
    let snapshot = graph.committed_snapshot()?;
    let properties = read_in_chunks(&ids, |chunk| {
        snapshot.node_properties_selective_batch(
            chunk,
            &["element_kind".into(), "revision_selected".into()],
            snapshot.view(),
        )
    })
    .db()?
    .committed_nodes(&snapshot, &ids)?;
    let kinds = properties
        .iter()
        .filter(|row| row.get("revision_selected") != Some(&Value::from(false)))
        .filter_map(|row| row.get("element_kind"));
    let mut counts = BTreeMap::new();
    for value in kinds {
        let Value::String(kind) = value else {
            return Err(DbError::invalid_value(
                format!("{value:?}"),
                "semantic element kind string",
            ));
        };
        *counts.entry(kind.to_string()).or_default() += 1;
    }
    Ok(counts)
}
