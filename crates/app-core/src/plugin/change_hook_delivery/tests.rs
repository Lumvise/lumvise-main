use super::*;
use lumvise_db_core::{
    ArtifactTextVector, ArtifactTextVectorizer, SemanticArtifact, SemanticElement,
};
use serde_json::json;

struct CountingSemanticPersistence {
    inner: std::sync::Arc<dyn lumvise_db_core::SemanticPersistence>,
    dirty_batches: std::sync::atomic::AtomicUsize,
    element_batches: std::sync::atomic::AtomicUsize,
    artifact_batches: std::sync::atomic::AtomicUsize,
    single_elements: std::sync::atomic::AtomicUsize,
    registration_reads: std::sync::atomic::AtomicUsize,
    registrations: std::sync::atomic::AtomicUsize,
    deregistrations: std::sync::atomic::AtomicUsize,
}

impl lumvise_db_core::SemanticPersistence for CountingSemanticPersistence {
    fn execute(
        &self,
        operation: SemanticOperation,
        control: &InvocationControl,
    ) -> lumvise_db_core::Result<SemanticResult> {
        use std::sync::atomic::Ordering::Relaxed;
        match &operation {
            SemanticOperation::ChangeHookDirtyBatch { .. } => {
                self.dirty_batches.fetch_add(1, Relaxed);
            }
            SemanticOperation::ElementsByIds { .. } => {
                self.element_batches.fetch_add(1, Relaxed);
            }
            SemanticOperation::ArtifactsForElements { .. } => {
                self.artifact_batches.fetch_add(1, Relaxed);
            }
            SemanticOperation::Element { .. } => {
                self.single_elements.fetch_add(1, Relaxed);
            }
            SemanticOperation::ChangeHookRegistrations => {
                self.registration_reads.fetch_add(1, Relaxed);
            }
            SemanticOperation::RegisterChangeHook { .. } => {
                self.registrations.fetch_add(1, Relaxed);
            }
            SemanticOperation::DeregisterChangeHook { .. } => {
                self.deregistrations.fetch_add(1, Relaxed);
            }
            _ => {}
        }
        self.inner.execute(operation, control)
    }
    fn readiness(&self) -> lumvise_db_core::Result<lumvise_db_core::SemanticReadiness> {
        self.inner.readiness()
    }
}

fn counted_semantic(
    inner: std::sync::Arc<dyn lumvise_db_core::SemanticPersistence>,
) -> std::sync::Arc<CountingSemanticPersistence> {
    std::sync::Arc::new(CountingSemanticPersistence {
        inner,
        dirty_batches: Default::default(),
        element_batches: Default::default(),
        artifact_batches: Default::default(),
        single_elements: Default::default(),
        registration_reads: Default::default(),
        registrations: Default::default(),
        deregistrations: Default::default(),
    })
}

#[test]
fn unavailable_vectorizer_preserves_pending_work_without_scanning_then_reads_one_batch() {
    use std::sync::{Arc, atomic::Ordering::Relaxed};
    let mut app = crate::AppCore::in_memory().unwrap();
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element("queued")],
            relationships: vec![],
        },
    );
    let counted = counted_semantic(Arc::clone(&app.semantic));
    app.semantic = counted.clone();
    for cycle in 0..3 {
        assert!(
            app.plugin_endpoints()
                .run_change_hook_cycle(cycle)
                .unwrap()
                .hooks
                .is_empty()
        );
    }
    assert_eq!(counted.dirty_batches.load(Relaxed), 0);
    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(TestVectorizer))
        .unwrap();
    let report = app.plugin_endpoints().run_change_hook_cycle(4).unwrap();
    assert!(
        report
            .hooks
            .iter()
            .any(|run| run.delivered == 1 && run.acknowledged)
    );
    assert_eq!(counted.element_batches.load(Relaxed), 1);
    assert_eq!(counted.single_elements.load(Relaxed), 0);
}

#[test]
fn idle_cycles_skip_registration_and_empty_vector_lookups_but_acknowledge_changes() {
    use std::sync::{Arc, atomic::Ordering::Relaxed};

    let mut app = crate::AppCore::in_memory().expect("app");
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element("initial name")],
            relationships: vec![],
        },
    );
    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(TestVectorizer))
        .expect("vectorizer");
    let counted = counted_semantic(Arc::clone(&app.semantic));
    app.semantic = counted.clone();

    let initial = app
        .plugin_endpoints()
        .run_change_hook_cycle(1)
        .expect("initial change cycle");
    let initial_vector = vector_run_for(&initial);
    assert_eq!(initial_vector.delivered, 1);
    assert!(initial_vector.acknowledged);
    let registrations = counted.registrations.load(Relaxed);
    let deregistrations = counted.deregistrations.load(Relaxed);
    let registration_reads = counted.registration_reads.load(Relaxed);
    let element_batches = counted.element_batches.load(Relaxed);
    let artifact_batches = counted.artifact_batches.load(Relaxed);
    let single_elements = counted.single_elements.load(Relaxed);

    for cycle in 2..5 {
        let idle = app
            .plugin_endpoints()
            .run_change_hook_cycle(cycle)
            .expect("idle cycle");
        let vector = vector_run_for(&idle);
        assert_eq!(vector.delivered, 0);
        assert!(
            vector.acknowledged,
            "empty batches still advance their watermark"
        );
    }
    assert_eq!(counted.registrations.load(Relaxed), registrations);
    assert_eq!(counted.deregistrations.load(Relaxed), deregistrations);
    assert_eq!(
        counted.registration_reads.load(Relaxed),
        registration_reads + 3
    );
    assert_eq!(counted.element_batches.load(Relaxed), element_batches);
    assert_eq!(counted.artifact_batches.load(Relaxed), artifact_batches);
    assert_eq!(counted.single_elements.load(Relaxed), single_elements);

    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element("changed name")],
            relationships: vec![],
        },
    );
    let changed = app
        .plugin_endpoints()
        .run_change_hook_cycle(5)
        .expect("changed cycle");
    let changed_vector = vector_run_for(&changed);
    assert_eq!(changed_vector.delivered, 1);
    assert!(changed_vector.acknowledged);
    assert_eq!(counted.registrations.load(Relaxed), registrations);
    assert_eq!(counted.deregistrations.load(Relaxed), deregistrations);
    assert_eq!(
        counted.registration_reads.load(Relaxed),
        registration_reads + 4
    );
    assert_eq!(counted.element_batches.load(Relaxed), element_batches + 1);
    assert_eq!(counted.artifact_batches.load(Relaxed), artifact_batches + 1);
}

struct TestVectorizer;

impl ArtifactTextVectorizer for TestVectorizer {
    fn vectorize_artifact_text(
        &self,
        text: &str,
        _task: lumvise_db_core::TextEmbeddingTask,
    ) -> lumvise_db_core::Result<ArtifactTextVector> {
        Ok(ArtifactTextVector {
            engine_id: "test-vectorizer".into(),
            model: Some("test-model".into()),
            dimensions: 2,
            vector: vec![text.len() as f32, 1.0],
            normalized: false,
            metadata: json!({}),
        })
    }
}

fn element(name: &str) -> SemanticElement {
    SemanticElement {
        revision_dependencies: Vec::new(),
        project_root: ONLINE_ROOT.into(),
        semantic_element_id: "element-1".into(),
        semantic_source_id: "source-1".into(),
        path: "src/lib.rs".into(),
        element_kind: "function".into(),
        name: name.into(),
        parent_element_id: None,
        content_fingerprint: None,
        start_line: Some(1),
        end_line: Some(1),
        lifecycle: "active".into(),
        match_evidence: None,
        metadata: json!({}),
    }
}

fn artifact(content: &str) -> SemanticArtifact {
    SemanticArtifact {
        artifact_id: "artifact-1".into(),
        semantic_element_id: "element-1".into(),
        artifact_kind: "documentation".into(),
        title: "Doc".into(),
        content_ref: None,
        content: Some(content.into()),
        searchable_text: None,
        content_size_bytes: Some(content.len()),
        dependencies: Vec::new(),
        metadata: json!({}),
    }
}

fn execute(app: &crate::AppCore, operation: SemanticOperation) -> SemanticResult {
    app.semantic
        .execute(operation, &InvocationControl::sixty_seconds())
        .expect("semantic operation")
}

/// Only names are embedded for a root that is not a local folder.
const ONLINE_ROOT: &str = "lumvise://projects/repo";

fn test_hook_name(root: &str) -> String {
    let engine = crate::plugin::VectorEngineIdentity {
        engine_id: "test-vectorizer".into(),
        model: Some("test-model".into()),
    };
    vector_hook_name(&engine, root)
}

fn vector_run_for(report: &ChangeHookCycleReport) -> &ChangeHookRun {
    report
        .hooks
        .iter()
        .find(|run| run.hook_name.starts_with(VECTOR_HOOK_PREFIX))
        .expect("vector hook")
}

#[test]
fn vector_hook_backfills_reconciles_and_is_idempotent() {
    let app = crate::AppCore::in_memory().expect("app");
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element_in(ONLINE_ROOT, "element-1", "old name")],
            relationships: vec![],
        },
    );
    execute(
        &app,
        SemanticOperation::UpsertArtifact {
            artifact: artifact("old body"),
            media_type: "text/plain".into(),
        },
    );
    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(TestVectorizer))
        .expect("vectorizer");

    let backfill = app
        .plugin_endpoints()
        .run_change_hook_cycle(1)
        .expect("backfill cycle");
    let vector_run = backfill
        .hooks
        .iter()
        .find(|run| run.hook_name.starts_with(VECTOR_HOOK_PREFIX))
        .expect("vector hook");
    assert!(vector_run.acknowledged);
    assert!(vector_run.delivered >= 1);

    let registrations = execute(&app, SemanticOperation::ChangeHookRegistrations);
    let SemanticResult::ChangeHookRegistrations(registrations) = registrations else {
        panic!("change-hook registrations");
    };
    assert!(registrations.iter().any(|registration| {
        registration.hook_name.starts_with(VECTOR_HOOK_PREFIX) && registration.watermark >= 0
    }));

    let element_search = execute(
        &app,
        SemanticOperation::SearchElementNameVectors {
            project_root: ONLINE_ROOT.into(),
            query: vec![8.0, 1.0],
            k: 1,
            engine_id: "test-vectorizer".into(),
            model: Some("test-model".into()),
        },
    );
    assert!(
        matches!(element_search, SemanticResult::ElementVectorSearch(results) if !results.is_empty())
    );
    let artifact_search = execute(
        &app,
        SemanticOperation::SearchArtifactTextVectors {
            project_root: ONLINE_ROOT.into(),
            query: vec![8.0, 1.0],
            k: 1,
            engine_id: "test-vectorizer".into(),
            model: Some("test-model".into()),
        },
    );
    assert!(
        matches!(artifact_search, SemanticResult::ArtifactVectorSearch(results) if !results.is_empty())
    );

    let idle = app
        .plugin_endpoints()
        .run_change_hook_cycle(2)
        .expect("idempotent cycle");
    let idle_vector = idle
        .hooks
        .iter()
        .find(|run| run.hook_name.starts_with(VECTOR_HOOK_PREFIX))
        .expect("vector hook");
    assert_eq!(idle_vector.delivered, 0);
    assert!(idle_vector.acknowledged);

    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element_in(ONLINE_ROOT, "element-1", "new name")],
            relationships: vec![],
        },
    );
    let changed = app
        .plugin_endpoints()
        .run_change_hook_cycle(3)
        .expect("changed cycle");
    let changed_vector = changed
        .hooks
        .iter()
        .find(|run| run.hook_name.starts_with(VECTOR_HOOK_PREFIX))
        .expect("vector hook");
    assert!(changed_vector.delivered >= 1);
    assert!(changed_vector.acknowledged);
}

fn element_in(root: &str, id: &str, name: &str) -> SemanticElement {
    SemanticElement {
        revision_dependencies: Vec::new(),
        project_root: root.into(),
        semantic_element_id: id.into(),
        semantic_source_id: "source-1".into(),
        path: "src/lib.rs".into(),
        element_kind: "function".into(),
        name: name.into(),
        parent_element_id: None,
        content_fingerprint: None,
        start_line: Some(1),
        end_line: Some(1),
        lifecycle: "active".into(),
        match_evidence: None,
        metadata: json!({}),
    }
}

fn artifact_in(id: &str, element_id: &str, content: &str) -> SemanticArtifact {
    SemanticArtifact {
        artifact_id: id.into(),
        semantic_element_id: element_id.into(),
        artifact_kind: "documentation".into(),
        title: "Doc".into(),
        content_ref: None,
        content: Some(content.into()),
        searchable_text: None,
        content_size_bytes: Some(content.len()),
        dependencies: Vec::new(),
        metadata: json!({}),
    }
}

/// Refuses change hooks for one project, as the desktop does for online projects.
struct RefusingHooks {
    inner: std::sync::Arc<dyn lumvise_db_core::SemanticPersistence>,
    refused_root: &'static str,
}

impl lumvise_db_core::SemanticPersistence for RefusingHooks {
    fn execute(
        &self,
        operation: SemanticOperation,
        control: &InvocationControl,
    ) -> lumvise_db_core::Result<SemanticResult> {
        if let SemanticOperation::RegisterChangeHook { scope, .. } = &operation
            && scope.project_root == self.refused_root
        {
            return Err(lumvise_db_core::DbError::invalid_value(
                self.refused_root,
                "a local project",
            ));
        }
        self.inner.execute(operation, control)
    }

    fn readiness(&self) -> lumvise_db_core::Result<lumvise_db_core::SemanticReadiness> {
        self.inner.readiness()
    }
}

#[test]
fn a_project_that_refuses_hooks_does_not_stop_delivery_for_the_others() {
    let mut app = crate::AppCore::in_memory().unwrap();
    // Projects are visited in name order, so the refusing one comes first.
    for (root, id) in [
        ("lumvise://projects/a-refusing", "a"),
        ("lumvise://projects/b-other", "b"),
    ] {
        execute(
            &app,
            SemanticOperation::SyncStructure {
                project_root: root.into(),
                elements: vec![element_in(root, id, "name")],
                relationships: vec![],
            },
        );
    }
    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(TestVectorizer))
        .unwrap();
    app.semantic = std::sync::Arc::new(RefusingHooks {
        inner: std::sync::Arc::clone(&app.semantic),
        refused_root: "lumvise://projects/a-refusing",
    });
    let report = app.plugin_endpoints().run_change_hook_cycle(1).unwrap();
    let ran = report
        .hooks
        .iter()
        .filter(|run| run.delivered == 1 && run.acknowledged)
        .map(|run| run.hook_name.clone())
        .collect::<Vec<_>>();
    assert_eq!(ran, [test_hook_name("lumvise://projects/b-other")]);
}

/// Fails `StoreArtifactTextVectors` for one poisoned project root (mirroring
/// an artifact whose owning semantic element was deleted out from under
/// it), passing every other operation through unchanged.
struct FaultInjectingSemanticPersistence {
    inner: std::sync::Arc<dyn lumvise_db_core::SemanticPersistence>,
    poisoned_root: String,
}

impl lumvise_db_core::SemanticPersistence for FaultInjectingSemanticPersistence {
    fn execute(
        &self,
        operation: SemanticOperation,
        control: &InvocationControl,
    ) -> lumvise_db_core::Result<SemanticResult> {
        if let SemanticOperation::StoreArtifactTextVectors { project_root, .. } = &operation
            && project_root == &self.poisoned_root
        {
            return Err(lumvise_db_core::DbError::invalid_value(
                project_root.clone(),
                "existing owning semantic element for artifact (test fault injection)",
            ));
        }
        self.inner.execute(operation, control)
    }

    fn readiness(&self) -> lumvise_db_core::Result<lumvise_db_core::SemanticReadiness> {
        self.inner.readiness()
    }
}

#[test]
fn removed_owner_keeps_knowledge_without_poisoning_vector_hook() {
    let app = crate::AppCore::in_memory().unwrap();
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![
                element_in(ONLINE_ROOT, "element-1", "old name"),
                element_in(ONLINE_ROOT, "keeper", "keeper"),
            ],
            relationships: vec![],
        },
    );
    execute(
        &app,
        SemanticOperation::UpsertArtifact {
            artifact: artifact("retained knowledge"),
            media_type: "text/plain".into(),
        },
    );
    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(TestVectorizer))
        .unwrap();
    app.plugin_endpoints().run_change_hook_cycle(1).unwrap();
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element_in(ONLINE_ROOT, "keeper", "keeper")],
            relationships: vec![],
        },
    );
    let report = app.plugin_endpoints().run_change_hook_cycle(2).unwrap();
    let run = report
        .hooks
        .iter()
        .find(|run| run.hook_name == test_hook_name(ONLINE_ROOT))
        .unwrap();
    assert!(
        run.acknowledged,
        "removal must advance the vector watermark"
    );
    let retained = execute(
        &app,
        SemanticOperation::ArtifactsForElements {
            semantic_element_ids: HashSet::from(["element-1".into()]),
        },
    );
    assert!(matches!(retained, SemanticResult::Artifacts(records) if records.len() == 1));
    let idle = app.plugin_endpoints().run_change_hook_cycle(3).unwrap();
    assert_eq!(
        idle.hooks
            .iter()
            .find(|run| run.hook_name == test_hook_name(ONLINE_ROOT))
            .unwrap()
            .delivered,
        0
    );
}

#[test]
fn one_broken_project_vector_hook_does_not_block_another_projects_delivery() {
    use std::sync::Arc;
    let mut app = crate::AppCore::in_memory().expect("app");
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: "lumvise://projects/broken".into(),
            elements: vec![element_in(
                "lumvise://projects/broken",
                "broken-element",
                "broken name",
            )],
            relationships: vec![],
        },
    );
    execute(
        &app,
        SemanticOperation::UpsertArtifact {
            artifact: artifact_in("broken-artifact", "broken-element", "broken body"),
            media_type: "text/plain".into(),
        },
    );
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: "lumvise://projects/healthy".into(),
            elements: vec![element_in(
                "lumvise://projects/healthy",
                "healthy-element",
                "healthy name",
            )],
            relationships: vec![],
        },
    );
    execute(
        &app,
        SemanticOperation::UpsertArtifact {
            artifact: artifact_in("healthy-artifact", "healthy-element", "healthy body"),
            media_type: "text/plain".into(),
        },
    );
    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(TestVectorizer))
        .expect("vectorizer");
    app.semantic = Arc::new(FaultInjectingSemanticPersistence {
        inner: Arc::clone(&app.semantic),
        poisoned_root: "lumvise://projects/broken".to_string(),
    });

    let report = app
        .plugin_endpoints()
        .run_change_hook_cycle(1)
        .expect("cycle must not abort when one project's hook fails");

    let healthy_hook_name = test_hook_name("lumvise://projects/healthy");
    let healthy_run = report
        .hooks
        .iter()
        .find(|run| run.hook_name == healthy_hook_name)
        .expect("healthy project's vector hook still ran in the same cycle");
    assert!(healthy_run.delivered >= 1);
    assert!(healthy_run.acknowledged);

    let broken_hook_name = test_hook_name("lumvise://projects/broken");
    assert!(
        report
            .hooks
            .iter()
            .all(|run| run.hook_name != broken_hook_name),
        "broken project's failing run must not be reported as delivered"
    );
}
#[test]
fn storage_trigger_route_preserves_typed_batch_through_host_invoke_frame() {
    let app = crate::AppCore::in_memory().expect("app");
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element("batch name")],
            relationships: vec![],
        },
    );
    let hook_name = "storage-trigger:test.storage:/repo".to_owned();
    execute(
        &app,
        SemanticOperation::RegisterChangeHook {
            hook_name: hook_name.clone(),
            scope: ChangeHookScope {
                project_root: ONLINE_ROOT.into(),
                entity_kinds: BTreeSet::from(["function".to_owned()]),
            },
        },
    );
    let batch = match execute(
        &app,
        SemanticOperation::ChangeHookDirtyBatch {
            hook_name,
            maximum_elements: HOOK_BATCH_SIZE,
        },
    ) {
        SemanticResult::ChangeHookBatch(batch) => batch,
        other => panic!("expected dirty batch, got {other:?}"),
    };
    assert!(
        !batch.changed.is_empty(),
        "fixture batch must contain a change"
    );

    let payload = change_hook_payload(ONLINE_ROOT, &batch).expect("typed route payload");
    let request = StorageTriggerRequest::from_value(payload.clone()).expect("typed request");
    assert_eq!(request.project_root, ONLINE_ROOT);
    assert_eq!(request.base_revision, batch.base_revision);
    assert_eq!(request.target_revision, batch.target_revision);
    assert_eq!(request.changed.len(), batch.changed.len());
    assert_eq!(request.changed[0].entity_id, "element-1");
    assert_eq!(request.changed[0].entity_kind, "function");
    assert_eq!(
        request.changed[0].disposition,
        StorageTriggerDisposition::Upserted
    );

    let runtime_request = crate::plugin::invocation::background_invocation_request(
        "test.storage",
        "trigger",
        payload,
        "delivery-1",
        std::time::Instant::now() + std::time::Duration::from_secs(60),
    );
    let message = WireMessage {
        protocol: CURRENT_PROTOCOL_VERSION,
        body: MessageBody::HostInvoke {
            session_id: "session-1".into(),
            invocation_id: runtime_request.context().request_id().into(),
            capability_id: "trigger".into(),
            input: runtime_request.input().clone(),
        },
    };
    let codec = FrameCodec::default();
    let decoded = codec
        .decode(&codec.encode(&message).expect("encode host invoke"))
        .expect("decode host invoke");
    let MessageBody::HostInvoke { input, .. } = decoded.body else {
        panic!("expected host invoke");
    };
    let decoded_request = StorageTriggerRequest::from_value(input).expect("decode typed request");
    assert_eq!(decoded_request, request);

    let response = WireMessage {
        protocol: CURRENT_PROTOCOL_VERSION,
        body: MessageBody::PluginResult {
            session_id: "session-1".into(),
            invocation_id: "delivery-1".into(),
            outcome: WireOutcome::Succeeded {
                value: StorageTriggerResponse { acknowledged: true }
                    .to_value()
                    .expect("encode typed response"),
            },
        },
    };
    let decoded_response = codec
        .decode(&codec.encode(&response).expect("encode plugin result"))
        .expect("decode plugin result");
    let MessageBody::PluginResult {
        outcome: WireOutcome::Succeeded { value },
        ..
    } = decoded_response.body
    else {
        panic!("expected successful plugin result");
    };
    assert_eq!(
        StorageTriggerResponse::from_value(value).expect("decode typed response"),
        StorageTriggerResponse { acknowledged: true }
    );
}

mod content_vectors;
mod vector_chunks;
mod vector_progress;

#[test]
fn hooks_of_a_plugin_that_starts_late_keep_their_position() {
    let app = crate::AppCore::in_memory().unwrap();
    execute(
        &app,
        SemanticOperation::SyncStructure {
            project_root: ONLINE_ROOT.into(),
            elements: vec![element("delivered")],
            relationships: vec![],
        },
    );
    let export = PublishedBackgroundExport {
        plugin_id: "late".into(),
        export_id: "changes".into(),
        kind: BackgroundExportKind::StorageTrigger {
            event_kinds: vec![],
            entity_kinds: vec![],
            delivery: serde_json::from_value(json!({
                "max_attempts": 1, "initial_backoff_ms": 1, "max_backoff_ms": 1,
                "dead_letter_max_entries": 1, "dead_letter_retention_seconds": 1
            }))
            .unwrap(),
        },
    };
    let enabled = ["late".to_string()];
    let endpoints = app.plugin_endpoints();
    let ensure = |exports: &[PublishedBackgroundExport], enabled: &[String]| {
        endpoints.ensure_internal_hooks(exports, enabled).unwrap()
    };
    let hooks = ensure(std::slice::from_ref(&export), &enabled);
    let SemanticResult::ChangeHookBatch(batch) = execute(
        &app,
        SemanticOperation::ChangeHookDirtyBatch {
            hook_name: hooks[0].hook_name.clone(),
            maximum_elements: 10,
        },
    ) else {
        panic!("dirty batch");
    };
    assert_eq!(batch.changed.len(), 1);
    execute(&app, SemanticOperation::AcknowledgeChangeHook { batch });
    let position = ensure(std::slice::from_ref(&export), &enabled);
    assert!(position[0].watermark > 0);

    assert_eq!(ensure(&[], &enabled), position, "not started yet");
    assert_eq!(ensure(&[export], &enabled), position);
    assert!(ensure(&[], &[]).is_empty(), "disabled or uninstalled");
}
