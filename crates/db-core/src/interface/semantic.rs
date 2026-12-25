use std::collections::HashSet;

use lumvise_resource_routing::InvocationControl;
use serde::{Deserialize, Serialize};

use crate::{
    ArtifactBlob, ChangeBatch, ChangeHookRegistration, ChangeHookScope, ChangedElement, DbError,
    ProjectIdentity, SemanticArtifact, SemanticBatchSyncReport, SemanticElement,
    SemanticGraphProjection, SemanticGraphProjectionRequest, SemanticPartition,
    SemanticProjectSnapshot, SemanticRelationship, SemanticSelectiveSubgraph,
    StoredArtifactTextVector, StoredSemanticElementNameVector, StoredSemanticElementTextVector,
    VectorSearchResult,
};

pub type PersistenceResult<T> = std::result::Result<T, DbError>;

/// Owned, engine-neutral semantic persistence requests.
/// Exclusive selector for one complete published semantic project snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectSnapshotScope {
    ProjectRoot(String),
    SemanticElement(String),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SemanticOperation {
    /// Resolves selected family members in one read without substituting historical bodies.
    RevisionFamilies(crate::SemanticRevisionFamilyQuery),
    /// Reads immutable connection definitions by exact ID, including unselected history.
    RevisionConnections(crate::SemanticRevisionConnectionQuery),
    /// Reads exact selected IDs plus the token required for a conditional publication.
    RevisionSelection {
        project_root: String,
        selection_id: String,
    },
    /// Reads scoped record/connection membership without hydrating unrelated bodies.
    RevisionSelectionMembers(crate::SemanticRevisionSelectionQuery),
    /// Reconstructs exact historical membership even when some payloads were collected.
    RevisionSelectionAt {
        project_root: String,
        selection_id: String,
        generation: i64,
    },
    /// Finds previously indexed clean Git content for explicit conditional selection.
    RevisionSourceAnchor {
        project_root: String,
        selection_id: String,
        anchor: crate::SemanticSourceAnchor,
    },
    /// Atomically accepts immutable record revisions or returns a typed stale-writer conflict.
    PublishRevisions(crate::SemanticRevisionPublication),
    /// Chooses available exact revisions, including explicit historical and public pins.
    SelectRevisions(crate::SemanticRevisionSelectionUpdate),
    /// Retains exact citation evidence; the source adapter binds its authenticated actor.
    AcquireCitationRetention(crate::SemanticCitationRetentionAcquire),
    /// Conditionally releases only that actor's original citation claim, without source disclosure.
    ReleaseCitationRetention(crate::SemanticCitationRetentionRelease),
    /// Resolves an exact old body or its explicit pruned state and accepted successors.
    ResolveRevision {
        project_root: String,
        record: crate::SemanticRecordRef,
    },
    /// Reads retained history for an authorized archive or persistence adapter.
    RevisionHistory {
        project_root: String,
    },
    PlanRevisionRetention {
        project_root: String,
        operation_id: String,
        policy: crate::SemanticRevisionRetentionPolicy,
    },
    CollectRevisionRetention {
        plan: crate::SemanticRevisionRetentionPlan,
        policy: crate::SemanticRevisionRetentionPolicy,
    },
    /// Lists local projects that were removed but whose history is still stored.
    RemovedProjects,
    /// Permanently deletes one bounded batch of a removed project's history. Repeat until
    /// `remaining_rows` is 0. Refused while records are selected, cited or live.
    DeleteRemovedProjectHistory {
        project_root: String,
        project_id: String,
    },
    /// Permanently deletes one bounded batch of saved generations that changed nothing, with their
    /// receipts. Repeat until `remaining_rows` is 0. All content and every real change stay readable.
    DeleteUnchangedHistory {
        project_root: String,
    },
    /// Creates and atomically publishes one complete validated PZ snapshot.
    CreatePzSnapshot {
        project_root: String,
        output_path: String,
    },
    SyncStructure {
        project_root: String,
        elements: Vec<SemanticElement>,
        relationships: Vec<SemanticRelationship>,
    },
    BeginProjectSnapshot {
        snapshot_id: String,
        project_root: String,
        partition_paths: Vec<String>,
        page_count: usize,
        /// The producer whose current records may be replaced at commit.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_instance_id: Option<String>,
    },
    StageProjectSnapshot {
        snapshot_id: String,
        page_index: usize,
        elements: Vec<SemanticElement>,
        relationships: Vec<SemanticRelationship>,
    },
    CommitProjectSnapshot {
        snapshot_id: String,
    },
    AbortProjectSnapshot {
        snapshot_id: String,
    },
    SyncPartition {
        partition: SemanticPartition,
        elements: Vec<SemanticElement>,
        relationships: Vec<SemanticRelationship>,
    },
    Element {
        semantic_element_id: String,
    },
    ElementsByIds {
        project_root: String,
        semantic_element_ids: HashSet<String>,
    },
    ElementsByIdsIncludingInactive {
        project_root: String,
        semantic_element_ids: HashSet<String>,
    },
    ArtifactsByIds {
        artifact_ids: HashSet<String>,
    },
    SearchElementCandidates {
        project_root: Option<String>,
        query: String,
        limit: usize,
    },
    SearchElementNameVectors {
        project_root: String,
        query: Vec<f32>,
        k: usize,
        engine_id: String,
        model: Option<String>,
    },
    StoreElementNameVectors {
        project_root: String,
        vectors: Vec<StoredSemanticElementNameVector>,
    },
    SearchElementTextVectors {
        project_root: String,
        query: Vec<f32>,
        k: usize,
        engine_id: String,
        model: Option<String>,
    },
    StoreElementTextVectors {
        project_root: String,
        vectors: Vec<StoredSemanticElementTextVector>,
    },
    /// Which of these elements need no new text vector from this engine and model.
    ElementsWithCurrentTextVectors {
        project_root: String,
        semantic_element_ids: HashSet<String>,
        engine_id: String,
        model: Option<String>,
    },
    /// Starts or observes an idempotent local-only publication of a complete section.
    BeginElementTextVectorGeneration {
        spec: crate::ElementTextVectorGenerationSpec,
    },
    /// Durably stages the next chunk; it remains invisible until complete publication.
    StageElementTextVectorChunk {
        key: crate::ElementTextVectorGenerationKey,
        chunk: u32,
        vector: Vec<f32>,
    },
    /// Atomically publishes every expected chunk, preserving the old set on conflict.
    CommitElementTextVectorGeneration {
        key: crate::ElementTextVectorGenerationKey,
    },
    /// Removes hidden chunks without undoing a previously committed generation.
    /// An absent key becomes a durable aborted tombstone, preventing a delayed begin.
    AbortElementTextVectorGeneration {
        key: crate::ElementTextVectorGenerationKey,
    },
    SearchArtifactTextVectors {
        project_root: String,
        query: Vec<f32>,
        k: usize,
        engine_id: String,
        model: Option<String>,
    },
    StoreArtifactTextVectors {
        project_root: String,
        vectors: Vec<StoredArtifactTextVector>,
    },
    RelationshipsFrom {
        semantic_element_id: String,
    },
    RelationshipsTouchingElements {
        semantic_element_ids: HashSet<String>,
    },
    Artifact {
        artifact_id: String,
    },
    ArtifactBlobGet {
        content_ref: String,
    },
    ArtifactBlobPut {
        content_ref: String,
        artifact_id: String,
        media_type: String,
        content: Vec<u8>,
    },
    ArtifactsForElements {
        semantic_element_ids: HashSet<String>,
    },
    ArtifactsForElementWithInheritance {
        semantic_element_id: String,
    },
    /// Lists artifacts that depend on one semantic element or artifact target.
    ArtifactDependents {
        target_kind: String,
        target_id: String,
    },
    UpsertArtifact {
        artifact: SemanticArtifact,
        media_type: String,
    },
    RemoveArtifact {
        artifact_id: String,
    },
    RemoveElement {
        semantic_element_id: String,
    },
    ProjectRoots,
    ProjectIdentity {
        project_root: String,
    },
    /// Reads current member rights, independently of public graph visibility.
    ProjectAccess {
        project_root: String,
    },
    SemanticRevision,
    ProjectArtifacts {
        project_root: String,
        artifact_namespace: Option<String>,
    },
    ProjectSnapshot {
        scope: ProjectSnapshotScope,
        artifact_namespace: Option<String>,
    },
    SelectiveSubgraph {
        project_root: String,
        root_element_id: String,
        artifact_namespace: Option<String>,
    },
    ProjectRendererGraph(SemanticGraphProjectionRequest),
    ChangesSinceRevision {
        scope: ChangeHookScope,
        after_revision: i64,
        limit: usize,
    },
    RegisterChangeHook {
        hook_name: String,
        scope: ChangeHookScope,
    },
    ChangeHookRegistrations,
    DeregisterChangeHook {
        hook_name: String,
    },
    ChangeHookDirtyBatch {
        hook_name: String,
        maximum_elements: usize,
    },
    AcknowledgeChangeHook {
        batch: ChangeBatch,
    },
    WaitForSemanticRevision {
        after_revision: i64,
        timeout_ms: Option<u64>,
    },
    Maintenance,
    /// Bounded cross-project identity lookup: unions exact matches on raw
    /// content fingerprint, normalized `(kind, name)`, and normalized
    /// `(kind, file name)`. Authorized to `builtin.knowledge` only.
    CandidateSourceElements {
        content_fingerprints: HashSet<String>,
        kind_name_keys: HashSet<String>,
        kind_file_name_keys: HashSet<String>,
    },
    ScopedRead(crate::ScopedSemanticRead),
    /// Counts project elements by kind without returning their records.
    ProjectElementCounts {
        project_root: String,
    },
    /// Imports one validated PZ snapshot into `project_root`. The archive's
    /// structure replaces the project's published structure; artifacts absent
    /// from the database are inserted with their blobs and text vectors, while
    /// existing artifact IDs stay authoritative and are kept unchanged.
    ImportPzSnapshot {
        project_root: String,
        input_path: String,
    },
    /// Captures complete owned project records without an archive-format conversion.
    /// Example: `SemanticOperation::ProjectArchive { project_root: "/repo".into() }`.
    ProjectArchive {
        project_root: String,
    },
    /// Reads live graph structure for search without waiting for publication.
    /// Records may span an in-progress write; the version is the last published watermark.
    /// Artifacts are omitted. Use revision observations for writes and ProjectArchive for export.
    /// Example: `SemanticOperation::SearchProjectStructure { project_root: "/repo".into() }`.
    SearchProjectStructure {
        project_root: String,
    },
    /// Reads a commit version since which the project's elements and relationships are unchanged,
    /// answered with `SemanticResult::SemanticRevision`. Adapters that cannot tell answer with a
    /// newer version, up to `i64::MAX`, which only costs the caller a reload.
    /// Example: a structure read at version 7 is current while this answers 7 or less.
    ProjectStructureRevision {
        project_root: String,
    },
    /// Reads acknowledged missing bodies still held by one selection, without hydrating payloads.
    UnavailableRevisions {
        project_root: String,
        selection_id: String,
    },
    /// Inspects actual immutable body presence without changing project state.
    /// Example: inspect `/repo` with `publication_operation_id: Some(pending_id)` before replay.
    InspectRevisionIntegrity {
        project_root: String,
        #[serde(default)]
        publication_operation_id: Option<String>,
    },
    /// Acknowledges exactly inspected source-body loss through the existing atomic publisher.
    /// Example: `SemanticOperation::RecoverRevisionIntegrity(request)` after explicit owner approval.
    RecoverRevisionIntegrity(crate::SemanticRevisionRecoveryRequest),
}

/// Stateless graph-derived delta page for transient external consumers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangesSinceRevisionPage {
    pub base_revision: i64,
    pub target_revision: i64,
    /// Latest published revision when the page was read; a consumer starts
    /// live at this value without replaying history.
    pub head_revision: i64,
    pub has_more: bool,
    pub changed: Vec<ChangedElement>,
}

/// Every successful semantic operation returns the data it observed or wrote.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum SemanticResult {
    ElementTextVectorGeneration(crate::ElementTextVectorGenerationStatus),
    RevisionFamilies(Vec<crate::SemanticRevisionRemap>),
    RevisionConnections(Vec<crate::SemanticRevisionConnection>),
    RevisionMembership(Option<crate::SemanticRevisionSelectionState>),
    RevisionObservation(Option<crate::SemanticRevisionSelectionObservation>),
    RevisionSelection(Option<crate::SemanticRevisionSelectionSnapshot>),
    RevisionPublication(crate::SemanticRevisionPublicationOutcome),
    RevisionResolution(Option<crate::SemanticRevisionResolution>),
    RevisionHistory(crate::SemanticRevisionState),
    RevisionRetentionPlan(crate::SemanticRevisionRetentionPlan),
    RevisionRetention(crate::SemanticRevisionRetentionReceipt),
    RemovedProjects(Vec<crate::RemovedProject>),
    HistoryDeletion(crate::HistoryDeletion),
    SyncStructure(SemanticBatchSyncReport),
    SyncPartition(SemanticBatchSyncReport),
    Element(Option<SemanticElement>),
    Elements(Vec<SemanticElement>),
    ElementVectorSearch(Vec<VectorSearchResult>),
    StoredElementNameVectors {
        count: usize,
    },
    StoredElementTextVectors {
        count: usize,
    },
    ElementsWithCurrentTextVectors(HashSet<String>),
    ArtifactVectorSearch(Vec<VectorSearchResult>),
    StoredArtifactTextVectors {
        count: usize,
    },
    Relationships(Vec<SemanticRelationship>),
    Artifact(Option<SemanticArtifact>),
    Artifacts(Vec<SemanticArtifact>),
    UpsertedArtifact {
        artifact_id: String,
    },
    ArtifactBlob(Option<ArtifactBlob>),
    Removed {
        removed: bool,
    },
    ProjectRoots(Vec<String>),
    ProjectIdentity(ProjectIdentity),
    ProjectAccess(crate::SemanticProjectAccess),
    SemanticRevision {
        commit_version: i64,
    },
    ProjectSnapshot(SemanticProjectSnapshot),
    SelectiveSubgraph(Option<SemanticSelectiveSubgraph>),
    RendererGraphProjection(SemanticGraphProjection),
    ChangesSinceRevision(ChangesSinceRevisionPage),
    PzSnapshot(crate::PzSnapshotResult),
    ChangeHookDeregistered {
        removed: bool,
    },
    ChangeHookRegistration(ChangeHookRegistration),
    ChangeHookRegistrations(Vec<ChangeHookRegistration>),
    ChangeHookBatch(ChangeBatch),
    ChangeHookAcknowledged {
        advanced: bool,
    },
    MaintenanceCompleted,
    SnapshotStaging {
        snapshot_id: String,
        staged_pages: usize,
        page_count: usize,
    },
    SnapshotCommitted(SemanticBatchSyncReport),
    SnapshotAborted {
        snapshot_id: String,
        discarded_pages: usize,
    },
    ScopedGraph(crate::SemanticScopedGraph),
    ProjectElementCounts {
        commit_version: i64,
        published_at: String,
        total_elements: usize,
        elements_by_kind: std::collections::BTreeMap<String, usize>,
    },
    PzImport(crate::PzImportResult),
    ProjectArchive(crate::SemanticArchive),
    UnavailableRevisions(Vec<crate::SemanticRevisionRecordHeader>),
    RevisionIntegrity(crate::SemanticRevisionIntegrityReport),
    RevisionRecovery(crate::SemanticRevisionRecoveryReceipt),
}

pub trait SemanticPersistence: Send + Sync {
    fn execute(
        &self,
        operation: SemanticOperation,
        control: &InvocationControl,
    ) -> PersistenceResult<SemanticResult>;
    fn readiness(&self) -> PersistenceResult<SemanticReadiness>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemanticReadiness {
    pub ready: bool,
}
