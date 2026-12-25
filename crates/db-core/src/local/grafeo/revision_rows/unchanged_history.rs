//! Permanently deletes saved generations that changed nothing, one bounded batch per call.
//!
//! The shared revision policy decides what may go. Each batch is one graph transaction and leaves
//! a complete project, so an interrupted deletion is simply repeated.
use super::*;
use crate::local::grafeo::graph_reads::read_in_chunks;
use crate::local::grafeo::graph_rows::StructureChange;
use crate::local::grafeo::semantic_storage::SemanticStorage;
use crate::local::sql::commits::begin_history_deletion;

/// Graph writers wait for one batch.
const DELETE_BATCH: usize = if cfg!(test) { 2 } else { 20_000 };

struct UnchangedRows {
    deleted: Vec<NodeId>,
    marked: Vec<(NodeId, String)>,
    remaining: usize,
}

impl SemanticStorage<'_> {
    pub(crate) fn delete_unchanged_history(&self, project_root: &str) -> Result<HistoryDeletion> {
        if project_root.contains("://") {
            return Err(DbError::invalid_value(
                project_root,
                "a local source project, not a document space or an online project",
            ));
        }
        let prepare = |graph: &IndexedGraph| prepare_batch(graph, project_root);
        let initial = self.graph.plan(&prepare)?;
        if initial.value().deleted.is_empty() {
            return Ok(HistoryDeletion {
                deleted_rows: 0,
                remaining_rows: 0,
            });
        }
        self.commit_prepared_graph_write_with_sql_start(
            initial,
            prepare,
            |transaction, _| begin_history_deletion(transaction),
            |_, _| Ok(()),
            |graph, _commit, collector, batch| {
                collector.structure = StructureChange::Nothing;
                for node in &batch.deleted {
                    graph.delete_node(*node)?;
                }
                for (node, payload) in batch.marked {
                    graph.set_node_property(node, ROW_PAYLOAD, Value::from(payload))?;
                }
                Ok(HistoryDeletion {
                    deleted_rows: batch.deleted.len(),
                    remaining_rows: batch.remaining,
                })
            },
            |_, _| Ok(()),
        )
    }
}

fn prepare_batch(graph: &IndexedGraph, root: &str) -> Result<UnchangedRows> {
    require_no_history_deletion(graph, root)?;
    let (state, nodes) = saved_generations(graph, root)?;
    let batch = state.unchanged_history_batch(DELETE_BATCH);
    let node = |kind: &str, identity: String| {
        let key = serde_json::to_string(&(root, kind, &identity))?;
        nodes
            .get(&key)
            .copied()
            .ok_or_else(|| DbError::invalid_value(identity, "a stored revision history row"))
    };
    let mut deleted = vec![];
    for operation in batch.operations {
        deleted.push(node("operation", operation)?);
    }
    for generation in &batch.generations {
        deleted.push(node("history", serde_json::to_string(generation)?)?);
    }
    let mut marked = vec![];
    for delta in batch.marked {
        let row = RevisionRow::History(delta);
        marked.push((
            node(row.kind(), row.identity()?)?,
            serde_json::to_string(&row)?,
        ));
    }
    Ok(UnchangedRows {
        deleted,
        marked,
        remaining: batch.remaining,
    })
}

/// The project's generations and receipts only: bodies and members of a large project stay unread.
fn saved_generations(
    graph: &IndexedGraph,
    root: &str,
) -> Result<(SemanticRevisionState, BTreeMap<String, NodeId>)> {
    let ids = graph
        .find_nodes_by_property(ROW_PROJECT, &Value::from(root))
        .db()?;
    let snapshot = graph.committed_snapshot()?;
    let keys = read_in_chunks(&ids, |chunk| {
        snapshot.node_property_batch(chunk, &ROW_KEY.into(), snapshot.view())
    })
    .db()?;
    let mut nodes = BTreeMap::new();
    for (id, key) in ids.into_iter().zip(keys) {
        let Some(Value::String(key)) = key else {
            continue;
        };
        let (_, kind, identity): (String, String, String) = serde_json::from_str(&key)?;
        if !matches!(kind.as_str(), "history" | "operation") {
            continue;
        }
        if nodes.insert(key.to_string(), id).is_some() {
            return Err(DbError::invalid_value(
                identity,
                format!("one stored {kind} row"),
            ));
        }
    }
    let ids = nodes.values().copied().collect::<Vec<_>>();
    let mut state = SemanticRevisionState {
        project_root: root.into(),
        ..Default::default()
    };
    for row in revision_rows_from_nodes(graph, &ids, UNCHECKED)? {
        match row {
            RevisionRow::History(delta) => state.selection_history.push(delta),
            RevisionRow::Operation(operation) => state.accepted_operations.push(operation),
            _ => {}
        }
    }
    Ok((state, nodes))
}

#[cfg(test)]
mod tests;
