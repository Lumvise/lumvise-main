//! Indexed fact loading for small publications; the shared Rust policy owns every revision decision.
use super::revision_rows::{self, LoadedRevisionState, RevisionRow};
use crate::local::grafeo::graph_reads::{ActiveCheck, GrafeoResult, UNCHECKED};
use crate::local::grafeo::indexed_graph::IndexedGraph;
use crate::*;
use grafeo::{NodeId, Value};
use std::collections::{BTreeMap, BTreeSet};

mod selected_state;
pub(super) use selected_state::load_selected_revision_state;

struct RevisionBasisRows<'a> {
    graph: &'a IndexedGraph,
    root: &'a str,
    context: &'a str,
    check: ActiveCheck<'a>,
    nodes: BTreeSet<NodeId>,
    records: BTreeMap<SemanticRecordRef, SemanticStoredRevision>,
    families: BTreeSet<SemanticRecordRef>,
    connections: BTreeSet<String>,
}

pub(super) fn load_connection_revision_state(
    graph: &IndexedGraph,
    query: &SemanticRevisionConnectionQuery,
) -> Result<SemanticRevisionState> {
    let mut nodes = revision_rows::revision_row_nodes(graph, &query.project_root, "project", "")?;
    for id in query.connection_ids.iter().collect::<BTreeSet<_>>() {
        nodes.extend(revision_rows::revision_row_nodes(
            graph,
            &query.project_root,
            "connection",
            id,
        )?);
    }
    let loaded = revision_rows::load_revision_nodes(
        graph,
        &query.project_root,
        0,
        0,
        nodes,
        None,
        BTreeMap::new(),
    )?;
    Ok(loaded.state)
}

pub(super) fn load_publication_basis(
    graph: &IndexedGraph,
    store: &super::graph_store::GraphStore,
    request: &SemanticRevisionPublication,
    commit_version: i64,
    now_ms: i64,
) -> Result<Option<LoadedRevisionState>> {
    if request
        .structure
        .as_ref()
        .is_some_and(|structure| structure.partition.is_none())
        || !revision_rows::revision_project_managed(graph, &request.project_root)?
    {
        return Ok(None);
    }
    let mut rows = RevisionBasisRows::new(
        graph,
        &request.project_root,
        &request.source_context,
        UNCHECKED,
    );
    rows.row("project", "")?;
    rows.row("selection", &request.selection_id)?;
    if let Some(base) = &request.producer_base {
        rows.row("selection", &base.selection_id)?;
    }
    rows.row("operation", &request.operation_id)?;
    rows.row("retention", &request.operation_id)?;
    rows.row("recovery", &request.operation_id)?;
    let context_key = serde_json::to_string(&(&request.project_root, &request.source_context))?;
    rows.indexed("revision_follow_context", &context_key)?;
    if let Some(structure) = &request.structure {
        if let Some(partition) = &structure.partition {
            rows.structure(store, partition, &request.selection_id)?;
        }
        for element in &structure.elements {
            rows.family(
                &SemanticRecordRef::element(&element.semantic_element_id),
                &request.selection_id,
            )?;
            for required in element.required_revisions() {
                rows.record(&required)?;
            }
        }
        for connection in &structure.relationships {
            rows.record(&SemanticRecordRef::element(&connection.source_element_id))?;
            rows.record(&SemanticRecordRef::element(&connection.target_element_id))?;
        }
        rows.published_connection_definitions(&structure.relationships, &request.selection_id)?;
    }
    for id in lumvise_semantic_revisions::requested_artifact_ids(request) {
        rows.family(&SemanticRecordRef::artifact(id), &request.selection_id)?;
    }
    for write in &request.artifacts {
        rows.family(
            &SemanticRecordRef::element(&write.artifact.semantic_element_id),
            &request.selection_id,
        )?;
        for reference in write.artifact.revision_dependencies() {
            rows.record(&reference)?;
        }
    }
    rows.memberships()?;
    Ok(Some(revision_rows::load_revision_nodes(
        graph,
        &request.project_root,
        commit_version,
        now_ms,
        rows.nodes.into_iter().collect(),
        None,
        BTreeMap::new(),
    )?))
}

/// The identities a selection change names; together with the current members of its selection
/// they determine every row its plan reads.
pub(super) struct SelectionChange<'a> {
    pub(super) project_root: &'a str,
    pub(super) selection_id: &'a str,
    pub(super) source_context: &'a str,
    pub(super) operation_ids: Vec<&'a str>,
    pub(super) records: &'a [SemanticRecordRef],
    pub(super) connection_ids: &'a [String],
}

/// Loads the rows one selection change plans with, or `None` for a project without revision rows.
///
/// A selection change never edits a body. Besides its own members it can only retire records it
/// removes, and freeze artifacts attached to an element it retires. An artifact that anything
/// else requires is already frozen, because the publication of that other record froze it.
pub(super) fn load_selection_basis(
    graph: &IndexedGraph,
    change: &SelectionChange<'_>,
    commit_version: i64,
    adoption: (&str, i64),
    check: ActiveCheck<'_>,
) -> Result<Option<LoadedRevisionState>> {
    let root = change.project_root;
    if !revision_rows::revision_project_managed(graph, root)? {
        return Ok(None);
    }
    let mut rows = RevisionBasisRows::new(graph, root, change.source_context, check);
    rows.row("project", "")?;
    for id in &change.operation_ids {
        for kind in ["operation", "retention", "recovery"] {
            rows.row(kind, id)?;
        }
    }
    let context_key = serde_json::to_string(&(root, change.source_context))?;
    rows.indexed("revision_follow_context", &context_key)?;
    let selection_key = serde_json::to_string(&(root, change.selection_id))?;
    let head = rows.indexed("revision_selection_key", &selection_key)?;
    let requested = change.records.iter().cloned().collect::<BTreeSet<_>>();
    let mut previous = BTreeSet::new();
    let mut connections = change
        .connection_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>();
    for row in revision_rows::revision_rows_from_nodes(graph, &head, check)? {
        match row {
            RevisionRow::Membership(row) => match row.member {
                SemanticRevisionMember::Record(record) => {
                    previous.insert(record);
                }
                SemanticRevisionMember::Connection(id) => {
                    connections.insert(id);
                }
            },
            RevisionRow::Selection(_) => {}
            _ => {
                return Err(DbError::invalid_value(
                    &selection_key,
                    "current selection metadata or membership",
                ));
            }
        }
    }
    for record in requested.union(&previous) {
        rows.record_row(record)?;
    }
    for id in &connections {
        rows.connection_rows(id)?;
    }
    for changed in requested.symmetric_difference(&previous) {
        // Another selection that still holds the record keeps it from being retired.
        rows.record_memberships(changed)?;
        // Only the default selection is projected, which notifies the owners of changed artifacts.
        if change.selection_id == revision_rows::DEFAULT_SELECTION
            && changed.kind == SemanticRecordKind::Artifact
        {
            let key = serde_json::to_string(&(root, &changed.record_id))?;
            rows.indexed("revision_association_artifact", &key)?;
        }
    }
    for removed in previous.difference(&requested) {
        if removed.kind == SemanticRecordKind::Element {
            for artifact in rows.attached_artifacts(&removed.record_id)? {
                rows.record_row(&artifact)?;
            }
        }
    }
    Ok(Some(revision_rows::load_checked_revision_nodes(
        graph,
        root,
        commit_version,
        rows.nodes.into_iter().collect(),
        Some(adoption),
        BTreeMap::new(),
        check,
    )?))
}

pub(super) fn load_revision_membership_state(
    graph: &IndexedGraph,
    store: &super::graph_store::GraphStore,
    query: &SemanticRevisionSelectionQuery,
    commit_version: i64,
    check: ActiveCheck<'_>,
) -> Result<SemanticRevisionState> {
    if query.structure_coverage == SemanticRevisionStructureCoverage::Project
        || !revision_rows::revision_project_managed(graph, &query.project_root)?
    {
        return load_selected_revision_state(
            graph,
            &query.project_root,
            &query.selection_id,
            commit_version,
            check,
        );
    }
    let metadata = revision_rows::revision_row_nodes(
        graph,
        &query.project_root,
        "selection",
        &query.selection_id,
    )?;
    let Some(node) = metadata.first() else {
        return Ok(SemanticRevisionState {
            project_root: query.project_root.clone(),
            commit_version,
            ..Default::default()
        });
    };
    let RevisionRow::Selection(selection) = revision_rows::revision_row_from_node(graph, *node)?
    else {
        return Err(DbError::invalid_value(
            &query.selection_id,
            "stored selection metadata",
        ));
    };
    let mut rows =
        RevisionBasisRows::new(graph, &query.project_root, &selection.source_context, check);
    rows.nodes.extend(metadata);
    rows.row("project", "")?;
    if let SemanticRevisionStructureCoverage::Partition(partition) = &query.structure_coverage {
        rows.structure(store, partition, &query.selection_id)?;
    }
    for id in &query.artifact_ids {
        rows.family(&SemanticRecordRef::artifact(id), &query.selection_id)?;
    }
    rows.memberships()?;
    Ok(revision_rows::load_revision_nodes(
        graph,
        &query.project_root,
        commit_version,
        0,
        rows.nodes.into_iter().collect(),
        None,
        rows.records,
    )?
    .state)
}

pub(super) fn load_selection_history_state(
    graph: &IndexedGraph,
    root: &str,
    selection_id: &str,
    commit_version: i64,
) -> Result<SemanticRevisionState> {
    let key = serde_json::to_string(&(root, selection_id))?;
    let mut nodes = graph
        .find_nodes_by_property("revision_history_selection_key", &Value::from(key))
        .db()?;
    nodes.extend(revision_rows::revision_row_nodes(
        graph, root, "project", "",
    )?);
    Ok(revision_rows::load_revision_nodes(
        graph,
        root,
        commit_version,
        0,
        nodes,
        None,
        BTreeMap::new(),
    )?
    .state)
}

impl<'a> RevisionBasisRows<'a> {
    fn new(
        graph: &'a IndexedGraph,
        root: &'a str,
        context: &'a str,
        check: ActiveCheck<'a>,
    ) -> Self {
        Self {
            graph,
            root,
            context,
            check,
            nodes: BTreeSet::new(),
            records: BTreeMap::new(),
            families: BTreeSet::new(),
            connections: BTreeSet::new(),
        }
    }

    fn row(&mut self, kind: &str, identity: &str) -> Result<()> {
        self.nodes.extend(revision_rows::revision_row_nodes(
            self.graph, self.root, kind, identity,
        )?);
        Ok(())
    }

    /// The header and body of one record, without the records it depends on.
    fn record_row(&mut self, reference: &SemanticRecordRef) -> Result<()> {
        (self.check)()?;
        self.row("record", &serde_json::to_string(reference)?)
    }

    /// One connection definition with both endpoints.
    fn connection_rows(&mut self, id: &str) -> Result<()> {
        for node in revision_rows::revision_row_nodes(self.graph, self.root, "connection", id)? {
            self.nodes.insert(node);
            let edge = self.connection_row(node)?.relationship;
            for endpoint in [&edge.source_element_id, &edge.target_element_id] {
                self.record_row(&SemanticRecordRef::element(endpoint))?;
            }
        }
        Ok(())
    }

    fn indexed(&mut self, property: &str, identity: &str) -> Result<Vec<NodeId>> {
        let nodes = self.index_candidates(property, identity)?;
        self.nodes.extend(nodes.iter().copied());
        Ok(nodes)
    }

    fn index_candidates(&self, property: &str, identity: &str) -> Result<Vec<NodeId>> {
        let mut candidates = Vec::new();
        for id in self
            .graph
            .find_nodes_by_property(property, &Value::from(identity))
            .db()?
        {
            (self.check)()?;
            if self.graph.get_node(id).db()?.is_some_and(|node| {
                node.has_label("SemanticRevisionRow")
                    && node
                        .get_property("revision_project_root")
                        .and_then(Value::as_str)
                        == Some(self.root)
            }) {
                candidates.push(id);
            }
        }
        Ok(candidates)
    }

    fn record(&mut self, reference: &SemanticRecordRef) -> Result<()> {
        if self.records.contains_key(reference) {
            return Ok(());
        }
        (self.check)()?;
        let Some((root, record)) = revision_rows::stored_revision_by_id(self.graph, reference)?
        else {
            return Ok(());
        };
        if root != self.root {
            return Err(DbError::invalid_value(
                &reference.record_id,
                format!("an exact revision in project `{}`", self.root),
            ));
        }
        let dependencies = body_dependencies(&record.body);
        self.records.insert(reference.clone(), record);
        self.row("record", &serde_json::to_string(reference)?)?;
        if reference.kind == SemanticRecordKind::Artifact {
            self.artifact_associations(&reference.record_id)?;
        }
        for dependency in dependencies {
            self.record(&dependency)?;
        }
        Ok(())
    }

    fn family(&mut self, reference: &SemanticRecordRef, selection_id: &str) -> Result<()> {
        self.record(reference)?;
        let mut pending = vec![reference.clone()];
        while let Some(record) = pending.pop() {
            if !self.families.insert(record.clone()) {
                continue;
            }
            if self.selected(selection_id, SemanticRevisionMember::Record(record.clone()))? {
                self.record(&record)?;
                continue;
            }
            // Policy follows the same ancestry links; intermediate bodies are not publication input.
            let newer = self.successors(&record)?;
            if newer.is_empty() && record.kind == SemanticRecordKind::Element {
                self.record(&record)?;
                if self.records.contains_key(&record) {
                    // An element that comes back takes the notes from where it ended.
                    self.associations(&record.record_id)?;
                }
            }
            pending.extend(newer);
        }
        Ok(())
    }

    fn successors(&mut self, reference: &SemanticRecordRef) -> Result<Vec<SemanticRecordRef>> {
        let key = serde_json::to_string(&(self.root, self.context, reference))?;
        let mut successors = Vec::new();
        for node in self.indexed("revision_link_older", &key)? {
            let RevisionRow::Link(link) = revision_rows::revision_row_from_node(self.graph, node)?
            else {
                return Err(DbError::invalid_value(key, "a scoped successor link"));
            };
            successors.push(link.newer);
        }
        Ok(successors)
    }

    fn memberships(&mut self) -> Result<()> {
        for reference in self.records.keys().cloned().collect::<Vec<_>>() {
            self.record_memberships(&reference)?;
        }
        for id in self.connections.iter().cloned().collect::<Vec<_>>() {
            for node in self.indexed("revision_membership_connection", &id)? {
                let row = revision_rows::revision_row_from_node(self.graph, node)?;
                let selection = row.membership_selection_id().ok_or_else(|| {
                    DbError::invalid_value(&id, "a selected connection membership")
                })?;
                self.row("selection", selection)?;
            }
        }
        Ok(())
    }

    /// Every selection that holds `reference`, with only this member of it.
    fn record_memberships(&mut self, reference: &SemanticRecordRef) -> Result<()> {
        let identity = serde_json::to_string(reference)?;
        for node in self.indexed("revision_membership_identity", &identity)? {
            let row = revision_rows::revision_row_from_node(self.graph, node)?;
            let selection = row
                .membership_selection_id()
                .ok_or_else(|| DbError::invalid_value(&identity, "a current membership row"))?;
            self.row("selection", selection)?;
        }
        Ok(())
    }

    fn structure(
        &mut self,
        store: &super::graph_store::GraphStore,
        partition: &SemanticPartition,
        selection_id: &str,
    ) -> Result<()> {
        for node in self.partition_headers(store, partition)? {
            self.structure_header(node, selection_id)?;
        }
        Ok(())
    }

    fn partition_headers(
        &self,
        store: &super::graph_store::GraphStore,
        partition: &SemanticPartition,
    ) -> Result<BTreeSet<NodeId>> {
        let mut headers = BTreeSet::new();
        for path in &partition.replace_paths {
            headers.extend(store.path_prefix_revision_headers(self.graph, self.root, path)?);
        }
        if partition.replace_paths.is_empty() {
            if let Some(provider) = &partition.provider_instance_id {
                let key = serde_json::to_string(&(self.root, provider))?;
                headers.extend(self.index_candidates("revision_record_provider", &key)?);
            }
        }
        Ok(headers)
    }

    fn structure_header(&mut self, node: NodeId, selection_id: &str) -> Result<()> {
        let RevisionRow::Record(header) = revision_rows::revision_row_from_node(self.graph, node)?
        else {
            return Err(DbError::invalid_value(
                node.to_string(),
                "a revision header in the path/provider index",
            ));
        };
        // A selected connection may still need this older owner as exact evidence.
        self.owned_connections(&header.record, selection_id)?;
        // Path headers retain navigation history; current membership seeds ordinary body reads.
        if !self.selected(
            selection_id,
            SemanticRevisionMember::Record(header.record.clone()),
        )? {
            return Ok(());
        }
        self.record(&header.record)?;
        self.associations(&header.record.record_id)
    }

    fn published_connection_definitions(
        &mut self,
        relationships: &[SemanticRelationship],
        selection_id: &str,
    ) -> Result<()> {
        let owners = relationships
            .iter()
            .map(|relationship| &relationship.source_element_id)
            .collect::<BTreeSet<_>>();
        for owner in owners {
            let nodes = self.connection_candidates(&SemanticRecordRef::element(owner))?;
            // Deselected definitions still reserve exact IDs; their bodies need not be hydrated.
            for node in nodes {
                self.include_published_connection(node, selection_id)?;
            }
        }
        Ok(())
    }

    fn include_published_connection(&mut self, node: NodeId, selection_id: &str) -> Result<()> {
        let connection = self.connection_row(node)?;
        let member = SemanticRevisionMember::Connection(connection.connection_id.clone());
        if self.selected(selection_id, member)? {
            // Projection needs exact endpoint bodies for selected definitions outside the partition.
            return self.include_connection(node, connection);
        }
        self.connections.insert(connection.connection_id);
        self.nodes.insert(node);
        Ok(())
    }

    fn owned_connections(
        &mut self,
        reference: &SemanticRecordRef,
        selection_id: &str,
    ) -> Result<()> {
        for node in self.connection_candidates(reference)? {
            let connection = self.connection_row(node)?;
            // Retained definitions reserve IDs even when their membership is not selected.
            self.nodes.insert(node);
            let member = SemanticRevisionMember::Connection(connection.connection_id.clone());
            if !self.selected(selection_id, member)? {
                continue;
            }
            self.include_connection(node, connection)?;
        }
        Ok(())
    }

    fn connection_candidates(&self, reference: &SemanticRecordRef) -> Result<Vec<NodeId>> {
        let key = serde_json::to_string(&(self.root, &reference.record_id))?;
        let mut candidates = Vec::new();
        for property in ["revision_connection_source", "revision_containment_target"] {
            candidates.extend(self.index_candidates(property, &key)?);
        }
        Ok(candidates)
    }

    fn connection_row(&self, node: NodeId) -> Result<SemanticRevisionConnection> {
        match revision_rows::revision_row_from_node(self.graph, node)? {
            RevisionRow::Connection(connection) => Ok(connection),
            _ => Err(DbError::invalid_value(
                node.to_string(),
                "a stored exact connection definition",
            )),
        }
    }

    fn include_connection(
        &mut self,
        node: NodeId,
        connection: SemanticRevisionConnection,
    ) -> Result<()> {
        self.nodes.insert(node);
        if !self.connections.insert(connection.connection_id) {
            return Ok(());
        }
        self.record(&SemanticRecordRef::element(
            &connection.relationship.source_element_id,
        ))?;
        self.record(&SemanticRecordRef::element(
            &connection.relationship.target_element_id,
        ))
    }

    fn selected(&self, selection_id: &str, member: SemanticRevisionMember) -> Result<bool> {
        let membership = RevisionRow::Membership(revision_rows::RevisionMembership {
            selection_id: selection_id.into(),
            member,
        });
        let identity = membership.identity()?;
        let Some(node) = self.membership_node(&identity)? else {
            return Ok(false);
        };
        let stored = revision_rows::revision_row_from_node(self.graph, node)?;
        if stored.kind() != "membership" || stored.identity()? != identity {
            return Err(DbError::invalid_value(
                identity,
                "the indexed selection membership",
            ));
        }
        Ok(true)
    }

    fn membership_node(&self, identity: &str) -> Result<Option<NodeId>> {
        let nodes =
            revision_rows::revision_row_nodes(self.graph, self.root, "membership", identity)?;
        match nodes.as_slice() {
            [] => Ok(None),
            [node] => Ok(Some(*node)),
            _ => {
                let key = serde_json::to_string(&(self.root, "membership", identity))?;
                revision_rows::validate_membership_row_copies(self.graph, self.root, &key, &nodes)?;
                Ok(nodes.into_iter().min())
            }
        }
    }

    fn associations(&mut self, element: &str) -> Result<()> {
        for artifact in self.attached_artifacts(element)? {
            self.record(&artifact)?;
        }
        Ok(())
    }

    fn attached_artifacts(&mut self, element: &str) -> Result<Vec<SemanticRecordRef>> {
        let key = serde_json::to_string(&(self.root, element))?;
        let mut artifacts = Vec::new();
        for node in self.indexed("revision_association_element", &key)? {
            let RevisionRow::Association(association) =
                revision_rows::revision_row_from_node(self.graph, node)?
            else {
                return Err(DbError::invalid_value(
                    element,
                    "a contextual artifact association",
                ));
            };
            artifacts.push(SemanticRecordRef::artifact(&association.artifact_id));
        }
        Ok(artifacts)
    }

    fn artifact_associations(&mut self, artifact: &str) -> Result<()> {
        let key = serde_json::to_string(&(self.root, artifact))?;
        for node in self.indexed("revision_association_artifact", &key)? {
            let RevisionRow::Association(association) =
                revision_rows::revision_row_from_node(self.graph, node)?
            else {
                return Err(DbError::invalid_value(
                    artifact,
                    "a contextual artifact association",
                ));
            };
            self.record(&SemanticRecordRef::element(
                &association.semantic_element_id,
            ))?;
        }
        Ok(())
    }
}

fn body_dependencies(body: &SemanticRevisionBody) -> Vec<SemanticRecordRef> {
    let mut references = body.intrinsic_dependencies();
    if let SemanticRevisionBody::Artifact(artifact) = body {
        references.push(SemanticRecordRef::element(&artifact.semantic_element_id));
    }
    references
}
