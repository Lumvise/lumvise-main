//! Permanently deletes what a removed local project left behind, one bounded batch per call.
//!
//! The first call only checks the project and marks its `project` row; until that row goes, as
//! the last one, nothing can be published into the project. Without the row the remaining
//! bodies would be adopted as a live project again. An interrupted deletion is simply repeated.
use super::contents::has_retained_content_reference;
use super::*;
use crate::local::grafeo::graph_reads::{CommittedGraph, GrafeoResult, read_in_chunks};
use crate::local::grafeo::graph_row_projection::string_property;
use crate::local::grafeo::graph_rows::nodes_by_label_and_property;
use crate::local::grafeo::revision_rows::{
    DEFAULT_SELECTION, history_deletion_started, revision_row_nodes, start_history_deletion,
};
use crate::local::sql::commits::begin_history_deletion;
use crate::local::sql::project_lineages::ProjectLineageRepository;
use grafeo::store::Node;
use grafeo::{Direction, NodeId, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Graph writers wait for one batch, and a crash inside it is repaired at the next start.
const DELETE_BATCH: usize = if cfg!(test) { 3 } else { 5_000 };

struct HistoryBatch {
    /// The first call: marks this `project` row, or a new one, and deletes nothing.
    start: Option<Option<NodeId>>,
    nodes: Vec<NodeId>,
    released_contents: Vec<String>,
    remaining_rows: usize,
}

impl SemanticStorage<'_> {
    /// Local projects without live content whose history is still stored.
    pub(crate) fn removed_projects(&self) -> Result<Vec<RemovedProject>> {
        let live = self.graph.project_roots()?;
        let lineages = ProjectLineageRepository::new(self.conn).all()?;
        self.graph.stable_read(|graph| {
            let mut removed = Vec::new();
            for (project_root, project_id) in lineages.into_iter().flat_map(|(root, id)| {
                stored_spellings(&root)
                    .into_iter()
                    .map(move |spelling| (spelling, id.clone()))
            }) {
                if live.contains(&project_root)
                    || require_local_source_project(&project_root).is_err()
                    || has_working_members(graph, &project_root)?
                {
                    continue;
                }
                let stored_rows = nodes_of(graph, "revision_project_root", &project_root)?.len()
                    + nodes_of(graph, "project_root", &project_root)?.len();
                if stored_rows > 0 {
                    removed.push(RemovedProject {
                        project_root,
                        project_id,
                        stored_rows,
                    });
                }
            }
            Ok(removed)
        })
    }

    pub(crate) fn delete_removed_project_history(
        &self,
        project_root: &str,
        project_id: &str,
    ) -> Result<RemovedProjectHistoryDeletion> {
        require_local_source_project(project_root)?;
        let lineages = ProjectLineageRepository::new(self.conn).all()?;
        if !lineages
            .iter()
            .any(|(root, id)| id == project_id && stored_spellings(root).contains(project_root))
        {
            return Err(DbError::invalid_value(
                project_id,
                format!("the stored project ID of `{project_root}`"),
            ));
        }
        let prepare = |graph: &IndexedGraph| prepare_batch(graph, project_root);
        let initial = self.graph.plan(&prepare)?;
        if initial.value().nodes.is_empty() && initial.value().start.is_none() {
            return Ok(RemovedProjectHistoryDeletion {
                deleted_rows: 0,
                remaining_rows: 0,
            });
        }
        self.commit_prepared_graph_write_with_sql_start(
            initial,
            prepare,
            // Contents go before the graph rows that name them: the other way round, a crash
            // in between would leave contents that nothing can find any more.
            |connection, batch| {
                let transaction = connection.unchecked_transaction()?;
                contents::remove_revision_contents(&transaction, &batch.released_contents)?;
                transaction.execute(
                    "DELETE FROM semantic_graph_projections WHERE project_root = ?1",
                    [project_root],
                )?;
                let version = begin_history_deletion(&transaction)?;
                transaction.commit()?;
                Ok(version)
            },
            |_, _| Ok(()),
            |graph, _commit, _collector, batch| {
                if let Some(project_row) = batch.start {
                    start_history_deletion(graph, project_root, project_id, project_row)?;
                }
                for node in &batch.nodes {
                    graph.delete_node(*node)?;
                }
                Ok(RemovedProjectHistoryDeletion {
                    deleted_rows: batch.nodes.len(),
                    remaining_rows: batch.remaining_rows,
                })
            },
            |_, _| Ok(()),
        )
    }
}

/// Private document spaces and online projects are never deleted through this path.
fn require_local_source_project(project_root: &str) -> Result<()> {
    if project_root.contains("://") {
        return Err(DbError::invalid_value(
            project_root,
            "a local source project, not a document space or an online project",
        ));
    }
    Ok(())
}

/// Lineages store every root with `/`; graph rows keep the spelling Windows gave the import.
fn stored_spellings(lineage_root: &str) -> BTreeSet<String> {
    [lineage_root.to_owned(), lineage_root.replace('/', "\\")].into()
}

fn nodes_of(graph: &IndexedGraph, property: &str, project_root: &str) -> Result<Vec<NodeId>> {
    graph
        .find_nodes_by_property(property, &Value::from(project_root))
        .db()
}

fn has_working_members(graph: &IndexedGraph, project_root: &str) -> Result<bool> {
    let key = serde_json::to_string(&(project_root, DEFAULT_SELECTION))?;
    // The selection row itself carries the key too; every further row is a member.
    Ok(nodes_of(graph, "revision_selection_key", &key)?.len() > 1)
}

fn prepare_batch(graph: &IndexedGraph, project_root: &str) -> Result<HistoryBatch> {
    let mut rows = nodes_of(graph, "revision_project_root", project_root)?;
    let mut bodies = nodes_of(graph, "project_root", project_root)?;
    let project_rows = revision_row_nodes(graph, project_root, "project", "")?;
    let stored_rows = rows.len() + bodies.len();
    let batch = |nodes: Vec<NodeId>, released_contents, deleted| HistoryBatch {
        nodes,
        released_contents,
        start: None,
        remaining_rows: stored_rows - deleted,
    };
    if stored_rows == 0 {
        return Ok(batch(vec![], vec![], 0));
    }
    if !history_deletion_started(graph, project_root)? {
        // Everything is checked before the first row goes, so a refusal changes nothing.
        require_unselected(graph, project_root, &rows)?;
        require_inactive(graph, project_root, &bodies)?;
        for body in &bodies {
            own_artifacts_beside(graph, project_root, *body)?;
        }
        return Ok(HistoryBatch {
            start: Some(project_rows.first().copied()),
            remaining_rows: stored_rows + usize::from(project_rows.is_empty()),
            ..batch(vec![], vec![], 0)
        });
    }
    rows.retain(|id| !project_rows.contains(id));
    if !rows.is_empty() {
        rows.truncate(DELETE_BATCH);
        require_unselected(graph, project_root, &rows)?;
        let deleted = rows.len();
        return Ok(batch(rows, vec![], deleted));
    }
    if bodies.is_empty() {
        return Ok(batch(project_rows, vec![], stored_rows));
    }
    let own = bodies.iter().copied().collect::<BTreeSet<_>>();
    bodies.truncate(DELETE_BATCH);
    require_inactive(graph, project_root, &bodies)?;
    let (nodes, released_contents) = with_attached_rows(graph, project_root, &bodies)?;
    let deleted = nodes.intersection(&own).count();
    Ok(batch(
        nodes.into_iter().collect(),
        released_contents,
        deleted,
    ))
}

/// A selected record means the project is in use, or another document cites this version.
fn require_unselected(graph: &IndexedGraph, project_root: &str, ids: &[NodeId]) -> Result<()> {
    let snapshot = graph.committed_snapshot()?;
    let keys = read_in_chunks(ids, |chunk| {
        snapshot.node_property_batch(chunk, &"revision_row_key".into(), snapshot.view())
    })
    .db()?;
    for (id, key) in ids.iter().zip(keys) {
        let key = key.as_ref().and_then(Value::as_str).unwrap_or_default();
        let (root, kind, identity): (String, String, String) = serde_json::from_str(key)
            .map_err(|_| DbError::invalid_value(id.to_string(), "a revision row key"))?;
        if root != project_root {
            return Err(foreign_row(*id, &root, project_root));
        }
        if kind == "membership" {
            return Err(DbError::invalid_value(
                identity,
                format!(
                    "no selected or cited records in `{project_root}`; its history is still in use"
                ),
            ));
        }
    }
    Ok(())
}

fn require_inactive(graph: &IndexedGraph, project_root: &str, ids: &[NodeId]) -> Result<()> {
    let snapshot = graph.committed_snapshot()?;
    let active = read_in_chunks(ids, |chunk| {
        snapshot.node_property_batch(chunk, &"active".into(), snapshot.view())
    })
    .db()?;
    if active.contains(&Some(Value::from(true))) {
        return Err(DbError::invalid_value(
            project_root,
            "a removed project; this one still has live elements",
        ));
    }
    Ok(())
}

/// The project's artifacts connected to `body`. Refuses a row of another project.
fn own_artifacts_beside(
    graph: &IndexedGraph,
    project_root: &str,
    body: NodeId,
) -> Result<Vec<NodeId>> {
    let snapshot = graph.committed_snapshot()?;
    let mut artifacts = Vec::new();
    for (neighbor, _) in snapshot
        .edges(body, Direction::Both, &[], snapshot.view())
        .db()?
    {
        let Some(neighbor) = graph.get_node(neighbor).db()? else {
            continue;
        };
        match owning_project(graph, &neighbor)? {
            Some(root) if root != project_root => {
                return Err(foreign_row(neighbor.id, &root, project_root));
            }
            Some(_) if neighbor.has_label("SemanticArtifact") => artifacts.push(neighbor.id),
            _ => {}
        }
    }
    Ok(artifacts)
}

/// Adds the rows that name no project themselves: artifact vectors, and older artifacts known
/// only through their owner. Stops when a connected row belongs to another project.
fn with_attached_rows(
    graph: &IndexedGraph,
    project_root: &str,
    bodies: &[NodeId],
) -> Result<(BTreeSet<NodeId>, Vec<String>)> {
    let mut nodes = BTreeSet::new();
    let mut artifacts = BTreeMap::new();
    for id in bodies {
        nodes.insert(*id);
        nodes.extend(own_artifacts_beside(graph, project_root, *id)?);
    }
    for id in nodes.clone() {
        let Some(node) = graph.get_node(id).db()? else {
            continue;
        };
        if !node.has_label("SemanticArtifact") {
            continue;
        }
        let Some(artifact_id) = string_property(&node, "artifact_id") else {
            continue;
        };
        for vector in nodes_by_label_and_property(
            graph,
            "SemanticArtifactVector",
            "artifact_id",
            &artifact_id,
        )? {
            nodes.insert(vector.id);
        }
        artifacts.insert(artifact_id, string_property(&node, "content_ref"));
    }
    let deleted = artifacts
        .iter()
        .map(|(id, reference)| (id.as_str(), reference.as_deref()))
        .collect::<BTreeMap<_, _>>();
    let mut released = Vec::new();
    // shortcut: attachments under other references stay, because a copied document in another
    // project may name them in its text; release them once those references are indexed.
    for reference in deleted.values().flatten().collect::<BTreeSet<_>>() {
        if reference.starts_with("revision-blob:")
            && !has_retained_content_reference(graph, reference, &deleted)?
        {
            released.push((*reference).to_owned());
        }
    }
    Ok((nodes, released))
}

fn owning_project(graph: &IndexedGraph, node: &Node) -> Result<Option<String>> {
    if let Some(root) = string_property(node, "project_root") {
        return Ok(Some(root));
    }
    let Some(owner) = string_property(node, "semantic_element_id") else {
        return Ok(None);
    };
    let owners =
        nodes_by_label_and_property(graph, "SemanticElement", "semantic_element_id", &owner)?;
    Ok(owners
        .first()
        .and_then(|owner| string_property(owner, "project_root")))
}

fn foreign_row(id: NodeId, found: &str, project_root: &str) -> DbError {
    DbError::invalid_value(
        format!("row {id} of `{found}`"),
        format!("only rows of `{project_root}`; nothing was deleted in this step"),
    )
}

#[cfg(test)]
mod tests;
