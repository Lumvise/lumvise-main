//! Loads every row of one selection. A project can hold hundreds of thousands, so each row is
//! read once, in steps that a few threads share.
use super::body_dependencies;
use crate::local::grafeo::graph_reads::{ActiveCheck, CommittedGraph, GrafeoResult};
use crate::local::grafeo::indexed_graph::IndexedGraph;
use crate::local::grafeo::revision_rows::{self, RevisionAssembly, RevisionRow, StoredRow};
use crate::*;
use grafeo::{NodeId, Snapshot, Value};
use std::collections::{BTreeMap, BTreeSet};

const READ_THREADS: usize = 8;
/// Rows read between two checks that the caller still waits.
const STEP: usize = 4_096;
/// Fewer rows are read faster without starting threads.
const PARALLEL_FROM: usize = 256;

pub(in super::super) fn load_selected_revision_state(
    graph: &IndexedGraph,
    root: &str,
    selection_id: &str,
    commit_version: i64,
    check: ActiveCheck<'_>,
) -> Result<SemanticRevisionState> {
    let source = Source {
        graph,
        snapshot: graph.committed_snapshot()?,
        root,
    };
    let project = source.keyed("project", "")?;
    if project.is_empty() {
        return Err(DbError::invalid_value(
            root,
            "a managed revision project for indexed selection reads",
        ));
    }
    let mut rows = Rows::default();
    rows.extend(project);

    let key = serde_json::to_string(&(root, selection_id))?;
    let mut pending = BTreeSet::new();
    let mut connections = BTreeSet::new();
    let selected = graph
        .find_nodes_by_property("revision_selection_key", &Value::from(key.as_str()))
        .db()?;
    for row in read_all(&selected, check, |id| source.scoped(*id))? {
        let Some(row) = row else { continue };
        match &row.value {
            RevisionRow::Membership(member) => match &member.member {
                SemanticRevisionMember::Record(record) => drop(pending.insert(record.clone())),
                SemanticRevisionMember::Connection(id) => drop(connections.insert(id.clone())),
            },
            RevisionRow::Selection(_) => {}
            _ => {
                return Err(DbError::invalid_value(
                    &key,
                    "current selection metadata or membership",
                ));
            }
        }
        rows.extend([row]);
    }

    let connections = connections.into_iter().collect::<Vec<_>>();
    for found in read_all(&connections, check, |id| source.keyed("connection", id))? {
        for row in &found {
            let RevisionRow::Connection(connection) = &row.value else {
                return Err(DbError::invalid_value(
                    row.id.to_string(),
                    "a stored exact connection definition",
                ));
            };
            for endpoint in [
                &connection.relationship.source_element_id,
                &connection.relationship.target_element_id,
            ] {
                pending.insert(SemanticRecordRef::element(endpoint));
            }
        }
        rows.extend(found);
    }

    let mut records = BTreeMap::new();
    let mut visited = BTreeSet::new();
    while !pending.is_empty() {
        let step = std::mem::take(&mut pending).into_iter().collect::<Vec<_>>();
        let loaded = read_all(&step, check, |reference| source.record(reference))?;
        visited.extend(step);
        for record in loaded.into_iter().flatten() {
            pending.extend(
                record
                    .requires
                    .into_iter()
                    .filter(|reference| !visited.contains(reference)),
            );
            rows.extend(record.rows);
            records.insert(record.stored.record.clone(), record.stored);
        }
    }

    let mut assembly = RevisionAssembly::new(root, commit_version, records);
    for row in rows.0.into_values() {
        assembly.add(graph, row)?;
    }
    Ok(assembly.finish()?.state)
}

/// Rows by node, so one that several members need is assembled once.
#[derive(Default)]
struct Rows(BTreeMap<NodeId, StoredRow>);

impl Rows {
    fn extend(&mut self, rows: impl IntoIterator<Item = StoredRow>) {
        self.0.extend(rows.into_iter().map(|row| (row.id, row)));
    }
}

struct LoadedRecord {
    stored: SemanticStoredRevision,
    rows: Vec<StoredRow>,
    requires: Vec<SemanticRecordRef>,
}

struct Source<'a> {
    graph: &'a IndexedGraph,
    snapshot: Snapshot,
    root: &'a str,
}

impl Source<'_> {
    fn keyed(&self, kind: &str, identity: &str) -> Result<Vec<StoredRow>> {
        let mut rows = Vec::new();
        for id in revision_rows::revision_row_key_nodes(self.graph, self.root, kind, identity)? {
            if let Some(node) = self.snapshot.node(id, self.snapshot.view()).db()? {
                rows.extend(revision_rows::stored_row(&node)?);
            }
        }
        Ok(rows)
    }

    /// The row at `id` when it belongs to this project; other projects may share a lookup value.
    fn scoped(&self, id: NodeId) -> Result<Option<StoredRow>> {
        let Some(node) = self.snapshot.node(id, self.snapshot.view()).db()? else {
            return Ok(None);
        };
        if node
            .get_property("revision_project_root")
            .and_then(Value::as_str)
            != Some(self.root)
        {
            return Ok(None);
        }
        revision_rows::stored_row(&node)
    }

    fn record(&self, reference: &SemanticRecordRef) -> Result<Option<LoadedRecord>> {
        let Some((root, stored)) = revision_rows::stored_revision_by_id(self.graph, reference)?
        else {
            return Ok(None);
        };
        if root != self.root {
            return Err(DbError::invalid_value(
                &reference.record_id,
                format!("an exact revision in project `{}`", self.root),
            ));
        }
        let mut requires = body_dependencies(&stored.body);
        let mut rows = self.keyed("record", &serde_json::to_string(reference)?)?;
        if reference.kind == SemanticRecordKind::Artifact {
            for row in self.associations(&reference.record_id)? {
                let RevisionRow::Association(association) = &row.value else {
                    return Err(DbError::invalid_value(
                        &reference.record_id,
                        "a contextual artifact association",
                    ));
                };
                requires.push(SemanticRecordRef::element(&association.semantic_element_id));
                rows.push(row);
            }
        }
        Ok(Some(LoadedRecord {
            stored,
            rows,
            requires,
        }))
    }

    fn associations(&self, artifact: &str) -> Result<Vec<StoredRow>> {
        let key = serde_json::to_string(&(self.root, artifact))?;
        self.graph
            .find_nodes_by_property("revision_association_artifact", &Value::from(key))
            .db()?
            .into_iter()
            .filter_map(|id| self.scoped(id).transpose())
            .collect()
    }
}

/// `read` for every item, in item order. `check` runs on this thread only, between steps.
fn read_all<I: Sync, T: Send>(
    items: &[I],
    check: ActiveCheck<'_>,
    read: impl Fn(&I) -> Result<T> + Sync,
) -> Result<Vec<T>> {
    let read_part = |part: &[I]| part.iter().map(&read).collect::<Result<Vec<_>>>();
    let mut results = Vec::with_capacity(items.len());
    for step in items.chunks(STEP) {
        check()?;
        if step.len() < PARALLEL_FROM {
            results.extend(read_part(step)?);
            continue;
        }
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(READ_THREADS));
        std::thread::scope(|scope| {
            let parts = step
                .chunks(step.len().div_ceil(threads))
                .map(|part| scope.spawn(|| read_part(part)))
                .collect::<Vec<_>>();
            for part in parts {
                results.extend(
                    part.join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))?,
                );
            }
            Ok::<_, DbError>(())
        })?;
    }
    Ok(results)
}
