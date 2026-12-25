//! A reader keeps its loaded structure while `ProjectStructureRevision` says it is unchanged, so an
//! answer that is too old hides changes and one that is too new only costs a reload.
use super::*;
use crate::*;
use serde_json::{Value, json};

const ROOT: &str = "/structure";
const OTHER: &str = "/other-structure";
const FINGERPRINT: &str = "fp1:000000000000000a:000000000000000a";

fn execute(db: &LocalPersistence, operation: SemanticOperation) -> SemanticResult {
    SemanticPersistence::execute(db, operation, &InvocationControl::sixty_seconds()).unwrap()
}

fn version(db: &LocalPersistence, operation: SemanticOperation) -> i64 {
    match execute(db, operation) {
        SemanticResult::SemanticRevision { commit_version } => commit_version,
        other => panic!("{other:?}; expected a commit version"),
    }
}

fn head(db: &LocalPersistence) -> i64 {
    version(db, SemanticOperation::SemanticRevision)
}

fn structure_revision(db: &LocalPersistence, root: &str) -> i64 {
    version(
        db,
        SemanticOperation::ProjectStructureRevision {
            project_root: root.into(),
        },
    )
}

/// What a reader of the project's elements and relationships can see, in both views.
fn structure(db: &LocalPersistence) -> Value {
    let views = [
        SemanticOperation::ProjectSnapshot {
            scope: ProjectSnapshotScope::ProjectRoot(ROOT.into()),
            artifact_namespace: None,
        },
        SemanticOperation::SearchProjectStructure {
            project_root: ROOT.into(),
        },
    ];
    json!(views.map(|view| match execute(db, view) {
        SemanticResult::ProjectSnapshot(snapshot) =>
            json!([snapshot.elements, snapshot.relationships]),
        other => panic!("{other:?}; expected a project snapshot"),
    }))
}

fn element(root: &str, id: &str, name: &str) -> SemanticElement {
    SemanticElement {
        project_root: root.into(),
        semantic_element_id: id.into(),
        semantic_source_id: "source".into(),
        path: "page.html".into(),
        element_kind: "html_section".into(),
        name: name.into(),
        parent_element_id: None,
        revision_dependencies: vec![],
        content_fingerprint: Some(FINGERPRINT.into()),
        start_line: Some(1),
        end_line: Some(1),
        lifecycle: "active".into(),
        match_evidence: None,
        metadata: json!({}),
    }
}

fn sync(db: &LocalPersistence, root: &str, id: &str, name: &str) {
    execute(
        db,
        SemanticOperation::SyncStructure {
            project_root: root.into(),
            elements: vec![element(root, id, name)],
            relationships: vec![],
        },
    );
}

fn fixture() -> LocalPersistence {
    let db = LocalPersistence::in_memory().unwrap();
    sync(&db, OTHER, "other", "other");
    sync(&db, ROOT, "section", "before");
    // The first revision publication adopts the project's current rows.
    publish(&db, "adopt", None, vec![note("adopted")], vec![]);
    db
}

fn project_id(db: &LocalPersistence) -> String {
    match execute(
        db,
        SemanticOperation::ProjectIdentity {
            project_root: ROOT.into(),
        },
    ) {
        SemanticResult::ProjectIdentity(identity) => identity.project_id,
        other => panic!("{other:?}; expected a project identity"),
    }
}

fn working(db: &LocalPersistence) -> Option<SemanticRevisionSelectionSnapshot> {
    match execute(
        db,
        SemanticOperation::RevisionSelection {
            project_root: ROOT.into(),
            selection_id: "working".into(),
        },
    ) {
        SemanticResult::RevisionSelection(selection) => selection,
        other => panic!("{other:?}; expected a selection"),
    }
}

fn accepted(result: &SemanticResult) {
    assert!(
        matches!(
            result,
            SemanticResult::RevisionPublication(SemanticRevisionPublicationOutcome::Accepted(_))
        ),
        "{result:?}; expected an accepted publication"
    );
}

fn publish(
    db: &LocalPersistence,
    operation_id: &str,
    elements: Option<Vec<SemanticElement>>,
    artifacts: Vec<SemanticArtifactRevisionWrite>,
    removed_artifact_ids: Vec<String>,
) {
    let head = working(db).unwrap();
    let request = SemanticRevisionPublication {
        operation_id: operation_id.into(),
        producer_base: None,
        project_root: ROOT.into(),
        project_id: project_id(db),
        selection_id: "working".into(),
        source_context: head.selection.source_context,
        expected: head.expectation,
        structure: elements.map(|elements| SemanticRevisionStructure {
            partition: None,
            elements,
            relationships: vec![],
        }),
        artifacts,
        removed_artifact_ids,
        source_anchor: None,
    };
    accepted(&execute(db, SemanticOperation::PublishRevisions(request)));
}

fn note(content: &str) -> SemanticArtifactRevisionWrite {
    SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: SemanticArtifact {
            artifact_id: "note".into(),
            semantic_element_id: "section".into(),
            artifact_kind: "annotation".into(),
            title: "Note".into(),
            content_ref: None,
            content: Some(content.into()),
            searchable_text: None,
            content_size_bytes: None,
            dependencies: vec![],
            metadata: json!({}),
        },
        media_type: "text/plain".into(),
    }
}

fn vector() -> ArtifactTextVector {
    ArtifactTextVector {
        engine_id: "engine".into(),
        model: None,
        dimensions: 2,
        vector: vec![1.0, 0.0],
        normalized: false,
        metadata: json!({}),
    }
}

fn store_generation(db: &LocalPersistence) {
    let key = ElementTextVectorGenerationKey {
        project_root: ROOT.into(),
        semantic_element_id: "section".into(),
        generation_id: "attempt".into(),
    };
    let spec = ElementTextVectorGenerationSpec {
        key: key.clone(),
        content_fingerprint: FINGERPRINT.into(),
        engine_id: "engine".into(),
        model: None,
        profile_fingerprint: "profile".into(),
        dimensions: 2,
        chunk_count: 1,
        chunk_plan_fingerprint: "ranges".into(),
    };
    for operation in [
        SemanticOperation::BeginElementTextVectorGeneration { spec },
        SemanticOperation::StageElementTextVectorChunk {
            key: key.clone(),
            chunk: 0,
            vector: vec![0.0, 1.0],
        },
        SemanticOperation::CommitElementTextVectorGeneration { key },
    ] {
        execute(db, operation);
    }
}

#[test]
fn notes_and_vectors_keep_a_loaded_structure_current() {
    let db = fixture();
    let loaded = structure(&db);
    let revision = structure_revision(&db, ROOT);
    type Step = (&'static str, fn(&LocalPersistence));
    let steps: [Step; 7] = [
        ("note update", |db| {
            publish(db, "update", None, vec![note("updated")], vec![]);
        }),
        ("note vector", |db| {
            execute(
                db,
                SemanticOperation::StoreArtifactTextVectors {
                    project_root: ROOT.into(),
                    vectors: vec![StoredArtifactTextVector {
                        artifact_id: "note".into(),
                        semantic_element_id: "section".into(),
                        source_text: "updated".into(),
                        vector: vector(),
                    }],
                },
            );
        }),
        ("element name vector", |db| {
            execute(
                db,
                SemanticOperation::StoreElementNameVectors {
                    project_root: ROOT.into(),
                    vectors: vec![StoredSemanticElementNameVector {
                        semantic_element_id: "section".into(),
                        project_root: ROOT.into(),
                        source_text: "before".into(),
                        vector: vector(),
                    }],
                },
            );
        }),
        ("element text vector", |db| {
            execute(
                db,
                SemanticOperation::StoreElementTextVectors {
                    project_root: ROOT.into(),
                    vectors: vec![StoredSemanticElementTextVector {
                        project_root: ROOT.into(),
                        semantic_element_id: "section".into(),
                        content_fingerprint: FINGERPRINT.into(),
                        chunk: 0,
                        vector: vector(),
                    }],
                },
            );
        }),
        ("staged text vectors", store_generation),
        ("note removal", |db| {
            publish(db, "remove", None, vec![], vec!["note".into()]);
        }),
        ("deleted unchanged saves", |db| {
            for id in ["same", "again"] {
                publish(db, id, None, vec![], vec![]);
            }
            let operation = SemanticOperation::DeleteUnchangedHistory {
                project_root: ROOT.into(),
            };
            let result = execute(db, operation);
            assert!(
                matches!(&result, SemanticResult::HistoryDeletion(done) if done.deleted_rows > 0),
                "{result:?}"
            );
        }),
    ];
    for (name, step) in steps {
        let before = head(&db);
        step(&db);
        assert!(head(&db) > before, "{name} must commit");
        assert_eq!(structure_revision(&db, ROOT), revision, "{name}");
        assert_eq!(structure(&db), loaded, "{name}");
    }
}

#[test]
fn a_code_change_outdates_only_its_own_project() {
    let db = fixture();
    let other = structure_revision(&db, OTHER);
    let loaded = structure(&db);

    publish(
        &db,
        "rename",
        Some(vec![element(ROOT, "section", "after")]),
        vec![],
        vec![],
    );
    assert_ne!(structure(&db), loaded);
    assert_eq!(structure_revision(&db, ROOT), head(&db));
    assert_eq!(structure_revision(&db, OTHER), other);

    // A write path that does not say what it changed outdates every project.
    sync(&db, OTHER, "other", "renamed");
    assert_eq!(structure_revision(&db, ROOT), head(&db));
    assert_eq!(structure_revision(&db, OTHER), head(&db));
}

#[test]
fn selecting_other_records_outdates_the_project_only_for_its_current_selection() {
    let db = fixture();
    let revision = structure_revision(&db, ROOT);
    let current = working(&db).unwrap();
    let select = |selection_id: &str, expected_generation, records| {
        accepted(&execute(
            &db,
            SemanticOperation::SelectRevisions(SemanticRevisionSelectionUpdate {
                operation_id: format!("select {selection_id}"),
                project_root: ROOT.into(),
                project_id: project_id(&db),
                selection_id: selection_id.into(),
                source_context: current.selection.source_context.clone(),
                expected_generation,
                artifact_edits: current.expectation.artifact_edits.clone(),
                mode: SemanticSelectionMode::Pinned,
                records,
                connection_ids: vec![],
                source_anchor: None,
            }),
        ));
    };
    let loaded = structure(&db);
    select("citation", 0, current.expectation.records.clone());
    assert_eq!(structure(&db), loaded);
    assert_eq!(structure_revision(&db, ROOT), revision);

    select("working", current.expectation.generation, vec![]);
    assert_ne!(structure(&db), loaded);
    assert_eq!(structure_revision(&db, ROOT), head(&db));
}

#[test]
fn a_restart_outdates_every_loaded_structure() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("structure.db");
    let db = LocalPersistence::open(&path).unwrap();
    sync(&db, ROOT, "section", "before");
    publish(&db, "adopt", None, vec![note("adopted")], vec![]);
    publish(&db, "update", None, vec![note("updated")], vec![]);
    assert!(structure_revision(&db, ROOT) < head(&db));
    drop(db);
    let db = LocalPersistence::open(&path).unwrap();
    assert_eq!(structure_revision(&db, ROOT), head(&db));
}
