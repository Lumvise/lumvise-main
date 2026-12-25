//! Grafeo row mapping for the shared revision policy. No publication or retention rules live here.
use super::committed_columns::CommittedPropertyRows;
use super::graph_reads::{
    ActiveCheck, CommittedGraph, GrafeoResult, UNCHECKED, read_in_active_chunks,
};
use super::graph_row_projection::string_property;
use super::graph_rows::checked_project_rows;
use super::graph_store::GraphTransaction;
use crate::local::grafeo::indexed_graph::IndexedGraph;
use crate::*;
use grafeo::{NodeId, Value};
use std::collections::BTreeMap;

mod integrity;
mod membership_copies;
mod unchanged_history;
pub(super) use integrity::{
    inspect_revision_integrity, prepare_recovery_rows, unavailable_selection_headers,
};
pub(super) use membership_copies::validate_membership_row_copies;

pub(super) const DEFAULT_SELECTION: &str = "working";
pub(super) const DEFAULT_SOURCE_CONTEXT: &str = "local";
const ROW_LABEL: &str = "SemanticRevisionRow";
const ROW_KEY: &str = "revision_row_key";
const ROW_PROJECT: &str = "revision_project_root";
const ROW_PAYLOAD: &str = "revision_row_json";
const RECORD_IDENTITY: &str = "revision_record_identity";
const SELECTION_KEY: &str = "revision_selection_key";
const MEMBERSHIP_IDENTITY: &str = "revision_membership_identity";
/// Set on the `project` row while a person deletes the project's history.
const HISTORY_DELETION: &str = "revision_history_deletion";

#[cfg(test)]
thread_local! {
    static REVISION_BODY_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn take_revision_body_reads() -> usize {
    REVISION_BODY_READS.with(|reads| reads.replace(0))
}

use crate::SemanticRevisionMember as RevisionMember;
pub(super) use crate::{
    SemanticRevisionMembership as RevisionMembership, SemanticRevisionMetadata as RevisionRow,
};

trait GrafeoRevisionRows {
    fn key(&self, project_root: &str) -> Result<String>;
    fn at_commit(self, commit_version: i64) -> Self;
    fn indexes(&self, root: &str) -> Result<Vec<(&'static str, String)>>;
}

trait GrafeoRevisionHeader {
    fn into_record(self, graph: &IndexedGraph) -> Result<SemanticStoredRevision>;
    fn read_body(&self, graph: &IndexedGraph) -> Result<SemanticRevisionBody>;
    fn read_present_body(&self, graph: &IndexedGraph) -> Result<Option<SemanticRevisionBody>>;
}

impl GrafeoRevisionHeader for SemanticRevisionRecordHeader {
    fn into_record(self, graph: &IndexedGraph) -> Result<SemanticStoredRevision> {
        let body = match self.payload_absence() {
            Some(absence) => absence,
            None => self.read_body(graph)?,
        };
        Ok(self.restore(body)?)
    }

    fn read_body(&self, graph: &IndexedGraph) -> Result<SemanticRevisionBody> {
        self.read_present_body(graph)?.ok_or_else(|| {
            DbError::invalid_value(
                &self.record.record_id,
                "one available immutable semantic body or an explicit pruned or unavailable header",
            )
        })
    }

    fn read_present_body(&self, graph: &IndexedGraph) -> Result<Option<SemanticRevisionBody>> {
        #[cfg(test)]
        REVISION_BODY_READS.with(|reads| reads.set(reads.get() + 1));
        let (label, property) = match self.record.kind {
            SemanticRecordKind::Element => ("SemanticElement", "semantic_element_id"),
            SemanticRecordKind::Artifact => ("SemanticArtifact", "artifact_id"),
        };
        let nodes = super::graph_rows::nodes_by_label_and_property(
            graph,
            label,
            property,
            &self.record.record_id,
        )?.into_iter().filter(|node| {
            matches!(node.get_property(property), Some(Value::String(id)) if id.as_str() == self.record.record_id)
        }).collect::<Vec<_>>();
        if nodes.is_empty() {
            return Ok(None);
        }
        let [node] = nodes.as_slice() else {
            return Err(DbError::invalid_value(
                &self.record.record_id,
                "one unique immutable semantic body; duplicate bodies cannot be acknowledged as missing",
            ));
        };
        match self.record.kind {
            SemanticRecordKind::Element => super::graph_rows::semantic_element_from_node(node)
                .map(SemanticRevisionBody::Element)
                .map(Some)
                .ok_or_else(|| {
                    DbError::invalid_value(
                        &self.record.record_id,
                        "a complete canonical element body",
                    )
                }),
            SemanticRecordKind::Artifact => super::graph_rows::semantic_artifact_from_node(node)
                .map(SemanticRevisionBody::Artifact)
                .map(Some)
                .ok_or_else(|| {
                    DbError::invalid_value(
                        &self.record.record_id,
                        "a complete canonical artifact body",
                    )
                }),
        }
    }
}

pub(super) struct LoadedRevisionState {
    pub state: SemanticRevisionState,
    pub adopted: bool,
    row_ids: BTreeMap<String, Vec<NodeId>>,
}

pub(super) struct PreparedRevisionRows {
    project_root: String,
    upserts: Vec<PreparedRevisionRow>,
    deletions: Vec<NodeId>,
}

struct PreparedRevisionRow {
    key: String,
    node_id: Option<NodeId>,
    payload: String,
    commit_row: Option<RevisionRow>,
    record_identity: Option<String>,
    selection_key: Option<String>,
    membership_identity: Option<String>,
    indexes: Vec<(&'static str, String)>,
}

pub(super) fn load_revision_state(
    graph: &IndexedGraph,
    root: &str,
    commit_version: i64,
    now_ms: i64,
    project_id: Option<&str>,
    check: ActiveCheck<'_>,
) -> Result<LoadedRevisionState> {
    let nodes = graph
        .find_nodes_by_property(ROW_PROJECT, &Value::from(root))
        .db()?;
    load_checked_revision_nodes(
        graph,
        root,
        commit_version,
        nodes,
        project_id.map(|identity| (identity, now_ms)),
        BTreeMap::new(),
        check,
    )
}

/// Reused bodies must belong to this same stable read lease; optimistic planners pass an empty map.
pub(super) fn load_revision_nodes(
    graph: &IndexedGraph,
    root: &str,
    commit_version: i64,
    now_ms: i64,
    nodes: Vec<NodeId>,
    adoption_identity: Option<&str>,
    loaded_records: BTreeMap<SemanticRecordRef, SemanticStoredRevision>,
) -> Result<LoadedRevisionState> {
    load_checked_revision_nodes(
        graph,
        root,
        commit_version,
        nodes,
        adoption_identity.map(|identity| (identity, now_ms)),
        loaded_records,
        UNCHECKED,
    )
}

/// `load_revision_nodes` for whole projects. `adoption` names the durable project identity and
/// the time at which a project without revision rows is adopted.
pub(super) fn load_checked_revision_nodes(
    graph: &IndexedGraph,
    root: &str,
    commit_version: i64,
    nodes: Vec<NodeId>,
    adoption: Option<(&str, i64)>,
    loaded_records: BTreeMap<SemanticRecordRef, SemanticStoredRevision>,
    check: ActiveCheck<'_>,
) -> Result<LoadedRevisionState> {
    let mut assembly = RevisionAssembly::new(root, commit_version, loaded_records);
    for id in nodes {
        check()?;
        if let Some(node) = graph.get_node(id).db()?
            && let Some(row) = stored_row(&node)?
        {
            assembly.add(graph, row)?;
        }
    }
    let LoadedRevisionState {
        mut state, row_ids, ..
    } = assembly.finish()?;
    let mut adopted = false;
    if let Some((identity, now_ms)) = adoption
        && row_ids.is_empty()
    {
        adopted = true;
        state.project_id = identity.into();
        let rows = checked_project_rows(graph, root, check)?;
        if !rows.elements.is_empty() || !rows.artifacts.is_empty() || !rows.relationships.is_empty()
        {
            state = SemanticRevisionState::adopt(
                root,
                &state.project_id,
                DEFAULT_SELECTION,
                DEFAULT_SOURCE_CONTEXT,
                rows.elements,
                rows.artifacts,
                rows.relationships,
                commit_version,
                now_ms,
            )?;
        }
    }
    if adoption.is_some_and(|(identity, _)| identity != state.project_id) {
        return Err(DbError::invalid_value(
            &state.project_id,
            "revision metadata matching the durable project lineage",
        ));
    }
    if adopted {
        state.normalize_order();
    }
    Ok(LoadedRevisionState {
        state,
        adopted,
        row_ids,
    })
}

/// One decoded `SemanticRevisionRow` node.
pub(super) struct StoredRow {
    pub(super) id: NodeId,
    key: String,
    pub(super) value: RevisionRow,
}

/// `None` for a node that is no revision row.
pub(super) fn stored_row(node: &grafeo::store::Node) -> Result<Option<StoredRow>> {
    if !node.has_label(ROW_LABEL) {
        return Ok(None);
    }
    let key = string_property(node, ROW_KEY)
        .ok_or_else(|| DbError::invalid_value(node.id.to_string(), "a revision row key"))?;
    let value = decode_revision_payload(node.id, node.get_property(ROW_PAYLOAD).cloned())?;
    Ok(Some(StoredRow {
        id: node.id,
        key,
        value,
    }))
}

/// Builds the state from its rows, in any order.
pub(super) struct RevisionAssembly {
    state: SemanticRevisionState,
    row_ids: BTreeMap<String, Vec<NodeId>>,
    memberships: BTreeMap<String, Vec<RevisionMember>>,
    loaded_records: BTreeMap<SemanticRecordRef, SemanticStoredRevision>,
}

impl RevisionAssembly {
    pub(super) fn new(
        root: &str,
        commit_version: i64,
        loaded_records: BTreeMap<SemanticRecordRef, SemanticStoredRevision>,
    ) -> Self {
        Self {
            state: SemanticRevisionState {
                project_root: root.into(),
                commit_version,
                ..Default::default()
            },
            row_ids: BTreeMap::new(),
            memberships: BTreeMap::new(),
            loaded_records,
        }
    }

    pub(super) fn add(&mut self, graph: &IndexedGraph, row: StoredRow) -> Result<()> {
        if let Some(copies) = self.row_ids.get_mut(&row.key) {
            copies.push(row.id);
            return validate_membership_row_copies(
                graph,
                &self.state.project_root,
                &row.key,
                copies,
            );
        }
        self.row_ids.insert(row.key, vec![row.id]);
        append_row(
            graph,
            &mut self.state,
            &mut self.memberships,
            row.value,
            &mut self.loaded_records,
        )
    }

    pub(super) fn finish(mut self) -> Result<LoadedRevisionState> {
        hydrate_memberships(&mut self.state, self.memberships)?;
        self.state.normalize_order();
        for copies in self.row_ids.values_mut() {
            copies.sort_unstable();
        }
        Ok(LoadedRevisionState {
            state: self.state,
            adopted: false,
            row_ids: self.row_ids,
        })
    }
}

fn append_row(
    graph: &IndexedGraph,
    state: &mut SemanticRevisionState,
    memberships: &mut BTreeMap<String, Vec<RevisionMember>>,
    row: RevisionRow,
    loaded_records: &mut BTreeMap<SemanticRecordRef, SemanticStoredRevision>,
) -> Result<()> {
    match row {
        RevisionRow::Project(project_id) => state.project_id = project_id,
        // Dependency discovery and assembly share the caller's stable graph lease.
        RevisionRow::Record(value) => {
            state
                .records
                .push(match loaded_records.remove(&value.record) {
                    Some(record) => record,
                    None => value.into_record(graph)?,
                })
        }
        RevisionRow::Connection(value) => state.connections.push(value),
        RevisionRow::Selection(selection) => {
            state.selections.push(SemanticRevisionSelectionState {
                selection,
                records: vec![],
                connection_ids: vec![],
            })
        }
        RevisionRow::Membership(value) => memberships
            .entry(value.selection_id)
            .or_default()
            .push(value.member),
        RevisionRow::History(value) => state.selection_history.push(value),
        RevisionRow::Link(value) => state.revision_links.push(value),
        RevisionRow::Association(value) => state.associations.push(value),
        RevisionRow::Operation(value) => state.accepted_operations.push(value),
        RevisionRow::Retention(value) => state.retention_operations.push(value),
        RevisionRow::Recovery(value) => state.recovery_operations.push(value),
    }
    Ok(())
}

fn hydrate_memberships(
    state: &mut SemanticRevisionState,
    memberships: BTreeMap<String, Vec<RevisionMember>>,
) -> Result<()> {
    for (selection_id, members) in memberships {
        let head = state
            .selections
            .iter_mut()
            .find(|head| head.selection.selection_id == selection_id)
            .ok_or_else(|| {
                DbError::invalid_value(&selection_id, "stored selection metadata for membership")
            })?;
        for member in members {
            match member {
                RevisionMember::Record(record) => head.records.push(record),
                RevisionMember::Connection(id) => head.connection_ids.push(id),
            }
        }
        head.records.sort();
        head.connection_ids.sort();
    }
    Ok(())
}

impl GrafeoRevisionRows for RevisionRow {
    fn key(&self, project_root: &str) -> Result<String> {
        Ok(serde_json::to_string(&(
            project_root,
            self.kind(),
            self.identity()?,
        ))?)
    }

    fn at_commit(mut self, commit_version: i64) -> Self {
        match &mut self {
            Self::Link(link) => link.commit_version = commit_version,
            Self::Operation(operation) => {
                operation.receipt.commit_version = commit_version;
                for link in &mut operation.receipt.revision_links {
                    link.commit_version = commit_version;
                }
            }
            Self::Retention(operation) => operation.receipt.commit_version = commit_version,
            Self::Recovery(operation) => operation.receipt.commit_version = commit_version,
            Self::History(delta) => delta.commit_version = commit_version,
            _ => {}
        }
        self
    }

    fn indexes(&self, root: &str) -> Result<Vec<(&'static str, String)>> {
        let mut indexes = vec![];
        match self {
            Self::Selection(selection) => indexes.push((
                "revision_follow_context",
                if selection.mode == SemanticSelectionMode::FollowAccepted {
                    serde_json::to_string(&(root, &selection.source_context))?
                } else {
                    String::new()
                },
            )),
            Self::Record(header) => {
                indexes.push((
                    "revision_unavailable_project",
                    if header.unavailable.is_some() {
                        root.into()
                    } else {
                        String::new()
                    },
                ));
                if let Some(scope) = &header.element_scope {
                    indexes.push(("revision_record_path", scope.path.clone()));
                    if let Some(provider) = &scope.provider_instance_id {
                        indexes.push((
                            "revision_record_provider",
                            serde_json::to_string(&(root, provider))?,
                        ));
                    }
                }
            }
            Self::Link(link) => {
                indexes.push((
                    "revision_link_older",
                    serde_json::to_string(&(root, &link.source_context, &link.older))?,
                ));
                indexes.push((
                    "revision_link_identity",
                    serde_json::to_string(&(root, &link.older))?,
                ));
            }
            Self::History(delta) => {
                indexes.push((
                    "revision_history_selection_key",
                    serde_json::to_string(&(root, &delta.selection.selection_id))?,
                ));
                if let Some(anchor) = &delta.selection.source_anchor {
                    if !anchor.dirty {
                        indexes.push((
                            "revision_source_anchor",
                            serde_json::to_string(&(root, &delta.selection.selection_id, anchor))?,
                        ));
                    }
                }
            }
            Self::Association(association) => {
                indexes.push((
                    "revision_association_element",
                    serde_json::to_string(&(root, &association.semantic_element_id))?,
                ));
                indexes.push((
                    "revision_association_artifact",
                    serde_json::to_string(&(root, &association.artifact_id))?,
                ));
            }
            Self::Connection(connection) => {
                indexes.push((
                    "revision_connection_source",
                    serde_json::to_string(&(root, &connection.relationship.source_element_id))?,
                ));
                if let Some(child) = connection.relationship.owned_element_ids().nth(1) {
                    indexes.push((
                        "revision_containment_target",
                        serde_json::to_string(&(root, child))?,
                    ));
                }
            }
            Self::Membership(RevisionMembership {
                member: RevisionMember::Connection(id),
                ..
            }) => {
                indexes.push(("revision_membership_connection", id.clone()));
            }
            _ => {}
        }
        Ok(indexes)
    }
}

impl LoadedRevisionState {
    pub(super) fn prepare_archive_restore(
        &self,
        after: &SemanticRevisionState,
    ) -> Result<PreparedRevisionRows> {
        let desired = after.metadata_rows();
        let obsolete = self.obsolete_archive_rows(&desired)?;
        let mut rows = self.prepare_rows(desired, obsolete)?;
        for row in &mut rows.upserts {
            // A restored acknowledgement keeps its original commit and operation identity.
            row.commit_row = None;
        }
        Ok(rows)
    }

    fn obsolete_archive_rows(&self, desired: &[RevisionRow]) -> Result<Vec<RevisionRow>> {
        let keys = desired
            .iter()
            .map(|row| row.key(&self.state.project_root))
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        let mut obsolete = vec![];
        for row in self.state.metadata_rows() {
            if !keys.contains(&row.key(&self.state.project_root)?) {
                obsolete.push(row);
            }
        }
        Ok(obsolete)
    }

    pub(super) fn prepare_publication(
        &self,
        plan: &SemanticRevisionPublicationPlan,
    ) -> Result<PreparedRevisionRows> {
        let mut rows = if self.adopted {
            self.state.metadata_rows()
        } else {
            vec![]
        };
        rows.push(RevisionRow::Project(self.state.project_id.clone()));
        rows.extend(
            plan.records
                .iter()
                .cloned()
                .map(|record| RevisionRow::Record(record.into())),
        );
        let connections = self
            .state
            .connections
            .iter()
            .map(|connection| &connection.connection_id)
            .collect::<std::collections::BTreeSet<_>>();
        rows.extend(
            plan.connections
                .iter()
                .filter(|connection| !connections.contains(&connection.connection_id))
                .cloned()
                .map(RevisionRow::Connection),
        );
        rows.extend(
            plan.selections
                .iter()
                .map(|head| RevisionRow::Selection(head.selection.clone())),
        );
        rows.extend(
            plan.selection_deltas
                .iter()
                .cloned()
                .map(RevisionRow::History),
        );
        let mut removed = vec![];
        for delta in &plan.selection_deltas {
            rows.extend(membership_rows(
                &delta.selection.selection_id,
                &delta.added_records,
                &delta.added_connection_ids,
            ));
            removed.extend(membership_rows(
                &delta.selection.selection_id,
                &delta.removed_records,
                &delta.removed_connection_ids,
            ));
        }
        rows.extend(plan.revision_links.iter().cloned().map(RevisionRow::Link));
        rows.extend(
            plan.associations
                .iter()
                .cloned()
                .map(RevisionRow::Association),
        );
        rows.extend(
            plan.accepted_operation
                .iter()
                .cloned()
                .map(RevisionRow::Operation),
        );
        self.prepare_rows(rows, removed)
    }

    pub(super) fn prepare_collection(
        &self,
        after: &SemanticRevisionState,
        receipt: &SemanticRevisionRetentionReceipt,
    ) -> Result<PreparedRevisionRows> {
        let pruned = receipt
            .pruned_records
            .iter()
            .collect::<std::collections::BTreeSet<_>>();
        let mut rows = if self.adopted {
            self.state.metadata_rows()
        } else {
            vec![]
        };
        rows.extend(
            after
                .records
                .iter()
                .filter(|stored| pruned.contains(&stored.record))
                .cloned()
                .map(|record| RevisionRow::Record(record.into())),
        );
        rows.extend(
            after
                .retention_operations
                .iter()
                .filter(|operation| operation.receipt.operation_id == receipt.operation_id)
                .cloned()
                .map(RevisionRow::Retention),
        );
        let surviving = after
            .associations
            .iter()
            .map(|row| &row.association_id)
            .collect::<std::collections::BTreeSet<_>>();
        let mut removed = self
            .state
            .associations
            .iter()
            .filter(|row| !surviving.contains(&row.association_id))
            .cloned()
            .map(RevisionRow::Association)
            .collect::<Vec<_>>();
        let connections = after
            .connections
            .iter()
            .map(|row| &row.connection_id)
            .collect::<std::collections::BTreeSet<_>>();
        removed.extend(
            self.state
                .connections
                .iter()
                .filter(|row| !connections.contains(&row.connection_id))
                .cloned()
                .map(RevisionRow::Connection),
        );
        self.prepare_rows(rows, removed)
    }

    fn prepare_rows(
        &self,
        rows: Vec<RevisionRow>,
        removed: Vec<RevisionRow>,
    ) -> Result<PreparedRevisionRows> {
        let mut keyed = BTreeMap::new();
        for row in rows {
            keyed.insert(row.key(&self.state.project_root)?, row);
        }
        let removed_keys = removed
            .iter()
            .map(|row| row.key(&self.state.project_root))
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        // Adoption seeds rows that do not exist yet; their removal must cancel the pending insert too.
        keyed.retain(|key, _| !removed_keys.contains(key));
        let upserts = keyed
            .into_iter()
            .map(|(key, row)| {
                let commit_row = matches!(
                    row,
                    RevisionRow::Link(_)
                        | RevisionRow::Operation(_)
                        | RevisionRow::Retention(_)
                        | RevisionRow::Recovery(_)
                        | RevisionRow::History(_)
                )
                .then(|| row.clone());
                let record_identity = match &row {
                    RevisionRow::Record(header) => Some(serde_json::to_string(&header.record)?),
                    _ => None,
                };
                let selection_id = match &row {
                    RevisionRow::Selection(selection) => Some(&selection.selection_id),
                    RevisionRow::Membership(member) => Some(&member.selection_id),
                    _ => None,
                };
                let selection_key = selection_id
                    .map(|id| serde_json::to_string(&(&self.state.project_root, id)))
                    .transpose()?;
                let membership_identity = match &row {
                    RevisionRow::Membership(RevisionMembership {
                        member: RevisionMember::Record(record),
                        ..
                    }) => Some(serde_json::to_string(record)?),
                    _ => None,
                };
                let indexes = row.indexes(&self.state.project_root)?;
                Ok(PreparedRevisionRow {
                    node_id: self
                        .row_ids
                        .get(&key)
                        .and_then(|copies| copies.first())
                        .copied(),
                    key,
                    payload: serde_json::to_string(&row)?,
                    commit_row,
                    record_identity,
                    selection_key,
                    membership_identity,
                    indexes,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Membership is a set: coalesce only validated physical copies in this same commit.
        let mut deletions = self
            .row_ids
            .values()
            .flat_map(|copies| copies.iter().skip(1).copied())
            .collect::<std::collections::BTreeSet<_>>();
        deletions.extend(
            removed_keys
                .iter()
                .flat_map(|key| self.row_ids.get(key).into_iter().flatten().copied()),
        );
        Ok(PreparedRevisionRows {
            project_root: self.state.project_root.clone(),
            upserts,
            deletions: deletions.into_iter().collect(),
        })
    }
}

fn membership_rows(
    selection_id: &str,
    records: &[SemanticRecordRef],
    connections: &[String],
) -> Vec<RevisionRow> {
    records
        .iter()
        .cloned()
        .map(RevisionMember::Record)
        .chain(connections.iter().cloned().map(RevisionMember::Connection))
        .map(|member| {
            RevisionRow::Membership(RevisionMembership {
                selection_id: selection_id.into(),
                member,
            })
        })
        .collect()
}

impl PreparedRevisionRows {
    pub(super) fn apply(self, graph: &GraphTransaction<'_>, commit_version: i64) -> Result<()> {
        for node_id in self.deletions {
            graph.delete_node(node_id)?;
        }
        for row in self.upserts {
            let payload = match row.commit_row {
                Some(value) => serde_json::to_string(&value.at_commit(commit_version))?,
                None => row.payload,
            };
            let node_id = if let Some(node_id) = row.node_id {
                graph.set_node_property(node_id, ROW_PAYLOAD, Value::from(payload))?;
                node_id
            } else {
                graph.create_node_with_props(
                    &[ROW_LABEL],
                    [
                        (ROW_PROJECT, Value::from(self.project_root.clone())),
                        (ROW_KEY, Value::from(row.key)),
                        (ROW_PAYLOAD, Value::from(payload)),
                    ],
                )?
            };
            if let Some(identity) = row.record_identity {
                graph.set_node_property(node_id, RECORD_IDENTITY, Value::from(identity))?;
            }
            if let Some(key) = row.selection_key {
                graph.set_node_property(node_id, SELECTION_KEY, Value::from(key))?;
            }
            if let Some(identity) = row.membership_identity {
                graph.set_node_property(node_id, MEMBERSHIP_IDENTITY, Value::from(identity))?;
            }
            for (property, value) in row.indexes {
                graph.set_node_property(node_id, property, Value::from(value))?;
            }
        }
        Ok(())
    }
}

pub(super) fn revision_project_managed(graph: &IndexedGraph, root: &str) -> Result<bool> {
    Ok(!revision_row_nodes(graph, root, "project", "")?.is_empty())
}

pub(super) fn history_deletion_started(graph: &IndexedGraph, root: &str) -> Result<bool> {
    let snapshot = graph.committed_snapshot()?;
    for id in revision_row_nodes(graph, root, "project", "")? {
        let started = snapshot
            .node_property(id, HISTORY_DELETION, snapshot.view())
            .db()?;
        if started == Some(Value::from(true)) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// New content must not meet half-deleted old rows: it could reuse an old body or generation.
pub(super) fn require_no_history_deletion(graph: &IndexedGraph, root: &str) -> Result<()> {
    if !history_deletion_started(graph, root)? {
        return Ok(());
    }
    Err(DbError::invalid_value(
        root,
        "a project whose history is not being deleted; finish that deletion under \
         \u{201c}Removed projects\u{201d} first",
    ))
}

/// Projects from before revisions have no `project` row yet, so one is created to carry the mark.
pub(super) fn start_history_deletion(
    graph: &GraphTransaction<'_>,
    root: &str,
    project_id: &str,
    project_row: Option<NodeId>,
) -> Result<()> {
    let id = match project_row {
        Some(id) => id,
        None => {
            let row = RevisionRow::Project(project_id.into());
            graph.create_node_with_props(
                &[ROW_LABEL],
                [
                    (ROW_PROJECT, Value::from(root)),
                    (ROW_KEY, Value::from(row.key(root)?)),
                    (ROW_PAYLOAD, Value::from(serde_json::to_string(&row)?)),
                ],
            )?
        }
    };
    graph.set_node_property(id, HISTORY_DELETION, Value::from(true))
}

pub(super) fn revision_row_nodes(
    graph: &IndexedGraph,
    root: &str,
    kind: &str,
    identity: &str,
) -> Result<Vec<NodeId>> {
    let mut rows = Vec::new();
    for id in revision_row_key_nodes(graph, root, kind, identity)? {
        if graph
            .get_node(id)
            .db()?
            .is_some_and(|node| node.has_label(ROW_LABEL))
        {
            rows.push(id);
        }
    }
    Ok(rows)
}

/// Nodes with this row key, without the check that they are revision rows.
pub(super) fn revision_row_key_nodes(
    graph: &IndexedGraph,
    root: &str,
    kind: &str,
    identity: &str,
) -> Result<Vec<NodeId>> {
    let key = serde_json::to_string(&(root, kind, identity))?;
    graph
        .find_nodes_by_property(ROW_KEY, &Value::from(key))
        .db()
}

pub(super) fn revision_row_from_node(graph: &IndexedGraph, id: NodeId) -> Result<RevisionRow> {
    // GRAFEO06-REVIEW(25): committed single-row payload read; 0.5 checked visibility at the current epoch.
    let snapshot = graph.committed_snapshot()?;
    let payload = snapshot
        .node_property(id, ROW_PAYLOAD, snapshot.view())
        .db()?;
    decode_revision_payload(id, payload)
}

pub(super) fn revision_rows_from_nodes(
    graph: &IndexedGraph,
    ids: &[NodeId],
    check: ActiveCheck<'_>,
) -> Result<Vec<RevisionRow>> {
    let snapshot = graph.committed_snapshot()?;
    let payloads = read_in_active_chunks(ids, check, |chunk| {
        snapshot.node_property_batch(chunk, &ROW_PAYLOAD.into(), snapshot.view())
    })?
    .committed_nodes(&snapshot, ids)?;
    ids.iter()
        .zip(payloads)
        .map(|(id, payload)| decode_revision_payload(*id, payload))
        .collect()
}

fn decode_revision_payload(id: NodeId, payload: Option<Value>) -> Result<RevisionRow> {
    let Some(Value::String(payload)) = payload else {
        return Err(DbError::invalid_value(
            id.to_string(),
            "a typed revision row payload",
        ));
    };
    Ok(serde_json::from_str(&payload)?)
}

pub(super) fn stored_revision_by_id(
    graph: &IndexedGraph,
    record: &SemanticRecordRef,
) -> Result<Option<(String, SemanticStoredRevision)>> {
    let identity = serde_json::to_string(record)?;
    let mut nodes = Vec::new();
    for id in graph
        .find_nodes_by_property(RECORD_IDENTITY, &Value::from(identity))
        .db()?
    {
        if let Some(node) = graph.get_node(id).db()?
            && node.has_label(ROW_LABEL)
        {
            nodes.push(node);
        }
    }
    if nodes.len() > 1 {
        return Err(DbError::invalid_value(
            &record.record_id,
            "one canonical revision identity across local project roots",
        ));
    }
    let Some(node) = nodes.into_iter().next() else {
        return Ok(None);
    };
    let root = string_property(&node, ROW_PROJECT).ok_or_else(|| {
        DbError::invalid_value(&record.record_id, "a stored revision project root")
    })?;
    let RevisionRow::Record(header) =
        decode_revision_payload(node.id, node.get_property(ROW_PAYLOAD).cloned())?
    else {
        return Err(DbError::invalid_value(
            &record.record_id,
            "a record header at a canonical revision identity",
        ));
    };
    Ok(Some((root, header.into_record(graph)?)))
}

pub(super) fn selected_project_snapshot(
    graph: &IndexedGraph,
    root: &str,
    commit_version: i64,
    published_at: &str,
    check: ActiveCheck<'_>,
) -> Result<Option<SemanticProjectSnapshot>> {
    if !revision_project_managed(graph, root)? {
        return Ok(None);
    }
    let state = super::revision_basis::load_selected_revision_state(
        graph,
        root,
        DEFAULT_SELECTION,
        commit_version,
        check,
    )?;
    let snapshot = state.snapshot(DEFAULT_SELECTION, published_at)?;
    let (elements, artifacts, relationships) = snapshot.map_or_else(Default::default, |snapshot| {
        (
            snapshot.elements,
            snapshot.artifacts,
            snapshot
                .connections
                .into_iter()
                .map(|edge| edge.relationship)
                .collect(),
        )
    });
    Ok(Some(SemanticProjectSnapshot {
        project_root: root.into(),
        commit_version,
        published_at: published_at.into(),
        elements,
        artifacts,
        relationships,
    }))
}

/// Unconditional producers must be ported before they may touch immutable revision-managed records.
pub(super) fn require_unmanaged_project(graph: &IndexedGraph, project_root: &str) -> Result<()> {
    if !revision_project_managed(graph, project_root)? {
        return Ok(());
    }
    Err(DbError::invalid_value(
        project_root,
        "a conditional PublishRevisions or SelectRevisions operation for a revision-managed project",
    ))
}

pub(super) fn require_unmanaged_element(graph: &IndexedGraph, element_id: &str) -> Result<()> {
    if let Some((root, _)) = stored_revision_by_id(graph, &SemanticRecordRef::element(element_id))?
    {
        return require_unmanaged_project(graph, &root);
    }
    if let Some(element) = super::graph_rows::semantic_element_by_id(graph, element_id)? {
        return require_unmanaged_project(graph, &element.project_root);
    }
    Ok(())
}

pub(super) fn require_unmanaged_artifact(graph: &IndexedGraph, artifact_id: &str) -> Result<()> {
    if let Some((root, _)) =
        stored_revision_by_id(graph, &SemanticRecordRef::artifact(artifact_id))?
    {
        return require_unmanaged_project(graph, &root);
    }
    if let Some(artifact) = super::graph_rows::semantic_artifact_by_id(graph, artifact_id)? {
        return require_unmanaged_element(graph, &artifact.semantic_element_id);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
