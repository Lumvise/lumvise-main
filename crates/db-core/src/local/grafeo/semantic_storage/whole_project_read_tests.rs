//! Whole-project reads next to waiting writers, publications and cancelled callers.
use super::*;
use crate::local::grafeo::graph_reads::ActiveCheck;
use crate::local::runtime::DbCore;
use crate::{
    SemanticArtifactRevisionWrite, SemanticGraphGranularity, SemanticGraphProjectionRequest,
    SemanticRevisionConnectionQuery, SemanticRevisionPublication,
    SemanticRevisionPublicationOutcome, SemanticRevisionStructure, SemanticSelectionExpectation,
};
use lumvise_resource_routing::InvocationControl;
use serde_json::json;
use std::sync::mpsc;
use std::time::Duration;

const ROOT: &str = "/repo";

/// Commit version and text of the one note, as one whole-project read reports them.
type NoteRead = fn(&SemanticStorage<'_>) -> Result<(i64, String)>;

const WHOLE_PROJECT_READS: [(&str, NoteRead); 3] = [
    ("snapshot", |storage| {
        let scope = ProjectSnapshotScope::ProjectRoot(ROOT.into());
        let snapshot = storage.project_snapshot(&scope, None)?;
        let text = snapshot.artifacts[0].content.clone().unwrap();
        Ok((snapshot.commit_version, text))
    }),
    ("file graph", |storage| {
        rendered_note(storage, SemanticGraphGranularity::File)
    }),
    ("function graph", |storage| {
        rendered_note(storage, SemanticGraphGranularity::Function)
    }),
];

fn rendered_note(
    storage: &SemanticStorage<'_>,
    granularity: SemanticGraphGranularity,
) -> Result<(i64, String)> {
    let graph = storage.project_renderer_graph(&SemanticGraphProjectionRequest {
        project_root: ROOT.into(),
        target_path: None,
        granularity,
        recursive: true,
        include_external: false,
        include_first_neighbors: false,
    })?;
    let note = graph.nodes.iter().find_map(|node| node.artifacts.first());
    Ok((graph.commit_version, note.unwrap().text.clone().unwrap()))
}

/// `file` owns the note; the others only make the project larger.
fn files(count: usize) -> Vec<SemanticElement> {
    let file = SemanticElement {
        revision_dependencies: Vec::new(),
        project_root: ROOT.into(),
        semantic_element_id: "file".into(),
        semantic_source_id: "source".into(),
        path: "main.rs".into(),
        element_kind: "file".into(),
        name: "main.rs".into(),
        parent_element_id: None,
        content_fingerprint: None,
        start_line: None,
        end_line: None,
        lifecycle: "active".into(),
        match_evidence: None,
        metadata: json!({}),
    };
    let mut files = vec![file; count];
    for (index, file) in files.iter_mut().enumerate().skip(1) {
        file.semantic_element_id = format!("file-{index}");
        file.path = format!("{index}.rs");
    }
    files
}

/// Saves the note and returns the accepted scope, which the next save has to expect.
fn save_note(
    storage: &SemanticStorage<'_>,
    expected: SemanticSelectionExpectation,
    elements: Vec<SemanticElement>,
    text: &str,
) -> SemanticSelectionExpectation {
    let project_id =
        crate::local::sql::project_lineages::ProjectLineageRepository::new(storage.conn)
            .get_or_create(ROOT)
            .unwrap()
            .project_id;
    let request = SemanticRevisionPublication {
        operation_id: format!("save-{text}"),
        producer_base: None,
        project_root: ROOT.into(),
        project_id,
        selection_id: "working".into(),
        source_context: "main".into(),
        expected,
        structure: Some(SemanticRevisionStructure {
            partition: None,
            elements,
            relationships: vec![],
        }),
        artifacts: vec![SemanticArtifactRevisionWrite {
            checkpoint: false,
            artifact: SemanticArtifact {
                artifact_id: "note".into(),
                semantic_element_id: "file".into(),
                artifact_kind: "annotation".into(),
                title: "Note".into(),
                content_ref: None,
                content: Some(text.into()),
                searchable_text: None,
                content_size_bytes: None,
                dependencies: vec![],
                metadata: json!({}),
            },
            media_type: "text/plain".into(),
        }],
        removed_artifact_ids: vec![],
        source_anchor: None,
    };
    match storage.publish_revisions(&request).unwrap() {
        SemanticRevisionPublicationOutcome::Accepted(receipt) => receipt.accepted_scope,
        conflict => panic!("expected an accepted note, got {conflict:?}"),
    }
}

fn project_with_note() -> (Arc<DbCore>, SemanticSelectionExpectation) {
    let db = Arc::new(DbCore::in_memory().unwrap());
    let expected = save_note(
        &db.storage_manager().semantic_storage(),
        SemanticSelectionExpectation::default(),
        files(1),
        "1",
    );
    (db, expected)
}

/// Starts `read` and leaves it waiting for SQL in its middle while `during` runs.
fn with_unfinished_read(
    db: &Arc<DbCore>,
    control: &InvocationControl,
    read: NoteRead,
    during: impl FnOnce(),
) -> Result<(i64, String)> {
    // An in-memory database has one SQL connection, so holding it stops the read.
    let sql = db.conn.write_conn();
    let reader = {
        let (db, control) = (Arc::clone(db), control.clone());
        std::thread::spawn(move || {
            read(
                &db.storage_manager()
                    .semantic_storage()
                    .with_control(control),
            )
        })
    };
    std::thread::sleep(Duration::from_millis(100));
    assert!(!reader.is_finished());
    during();
    drop(sql);
    reader.join().unwrap()
}

#[test]
fn a_small_read_finishes_while_a_whole_project_read_and_a_writer_are_waiting() {
    for (name, read) in WHOLE_PROJECT_READS {
        let (db, _) = project_with_note();
        let project_id = db
            .storage_manager()
            .semantic_storage()
            .revision_history(ROOT)
            .unwrap()
            .project_id;
        let note = with_unfinished_read(&db, &InvocationControl::sixty_seconds(), read, || {
            let writer = Arc::clone(&db);
            std::thread::spawn(move || writer.graph.write(|_| Ok(())).unwrap());
            std::thread::sleep(Duration::from_millis(100));
            let (done, finished) = mpsc::channel();
            let small = Arc::clone(&db);
            std::thread::spawn(move || {
                let query = SemanticRevisionConnectionQuery {
                    project_root: ROOT.into(),
                    project_id,
                    connection_ids: vec![],
                };
                let storage = small.storage_manager().semantic_storage();
                done.send(storage.revision_connections(&query).is_ok())
            });
            assert_eq!(
                finished.recv_timeout(Duration::from_secs(5)),
                Ok(true),
                "{name}"
            );
        });
        assert_eq!(note.unwrap().1, "1", "{name}");
    }
}

#[test]
fn a_cancelled_whole_project_read_stops_instead_of_finishing() {
    for (name, read) in WHOLE_PROJECT_READS {
        let (db, _) = project_with_note();
        let control = InvocationControl::sixty_seconds();
        let error = with_unfinished_read(&db, &control, read, || control.cancel()).unwrap_err();
        assert!(
            error.to_string().contains("cancelled invocation"),
            "{name}: {error}"
        );
    }
}

#[test]
fn every_row_group_of_a_whole_project_read_is_cancellable() {
    let checks = |count: usize, managed: bool| {
        let db = DbCore::in_memory().unwrap();
        let storage = db.storage_manager().semantic_storage();
        if managed {
            save_note(&storage, Default::default(), files(count), "1");
        } else {
            let synced = storage.sync_semantic_structure(ROOT, &files(count), &[]);
            assert_eq!(synced.unwrap().elements_upserted, count);
        }
        let count_checks = |read: &dyn Fn(ActiveCheck<'_>) -> Result<()>| {
            let calls = std::cell::Cell::new(0);
            read(&|| {
                calls.set(calls.get() + 1);
                Ok(())
            })
            .unwrap();
            // A failure at any point ends the read.
            for stop in [1, calls.get() / 2, calls.get()] {
                let seen = std::cell::Cell::new(0);
                let stopped = read(&|| {
                    seen.set(seen.get() + 1);
                    if seen.get() == stop {
                        return Err(DbError::invalid_value("stopped", "active"));
                    }
                    Ok(())
                });
                assert!(stopped.is_err() && seen.get() == stop);
            }
            calls.get()
        };
        db.graph.read_open(|graph| {
            let scope = ProjectSnapshotScope::ProjectRoot(ROOT.into());
            let snapshot = count_checks(&|check| {
                project_snapshot(graph, &scope, None, 1, String::new(), check).map(drop)
            });
            let request = reads::canonical_file_projection_request(ROOT);
            let rendered = count_checks(&|check| {
                project_renderer_graph(graph, &request, 1, String::new(), check).map(drop)
            });
            [snapshot, rendered]
        })
    };
    for managed in [false, true] {
        // Managed projects are read in larger steps, which a few threads share.
        let many = if managed { 5_000 } else { 300 };
        let (small, large) = (checks(1, managed), checks(many, managed));
        for (small, large) in small.into_iter().zip(large) {
            assert!(large >= small + 2, "managed: {managed}, {small} -> {large}");
        }
    }
}

#[test]
fn whole_project_reads_during_publications_return_one_published_commit() {
    for (name, read) in WHOLE_PROJECT_READS {
        let (db, mut expected) = project_with_note();
        let first = read(&db.storage_manager().semantic_storage()).unwrap().0;
        let writer = {
            let db = Arc::clone(&db);
            std::thread::spawn(move || {
                let storage = db.storage_manager().semantic_storage();
                for text in 2..=30 {
                    expected = save_note(&storage, expected, files(1), &text.to_string());
                }
            })
        };
        let storage = db.storage_manager().semantic_storage();
        let mut seen = BTreeSet::new();
        while !writer.is_finished() {
            let (commit_version, text) = read(&storage).unwrap();
            // Every publication is one commit and saves the next number.
            assert_eq!(text, (commit_version - first + 1).to_string(), "{name}");
            seen.insert(commit_version);
        }
        writer.join().unwrap();
        assert!(seen.len() > 5, "{name}: reads never met a publication");
    }
}
