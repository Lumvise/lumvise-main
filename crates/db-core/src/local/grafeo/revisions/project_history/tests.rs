use crate::local::sql::commits::{
    begin_history_deletion, fail_semantic_commit, publish_semantic_commit,
    published_commit_timestamp, resolve_interrupted_history_deletions,
};
use crate::*;
use lumvise_resource_routing::InvocationControl;
use serde_json::json;

const REMOVED: &str = "/removed";
const KEPT: &str = "/removed/nested";

fn run(local: &LocalPersistence, operation: SemanticOperation) -> Result<SemanticResult> {
    SemanticPersistence::execute(local, operation, &InvocationControl::sixty_seconds())
}

fn project_id(local: &LocalPersistence, root: &str) -> String {
    match run(
        local,
        SemanticOperation::ProjectIdentity {
            project_root: root.into(),
        },
    ) {
        Ok(SemanticResult::ProjectIdentity(identity)) => identity.project_id,
        other => panic!("{other:?}; expected an identity"),
    }
}

fn history(local: &LocalPersistence, root: &str) -> SemanticRevisionState {
    match run(
        local,
        SemanticOperation::RevisionHistory {
            project_root: root.into(),
        },
    ) {
        Ok(SemanticResult::RevisionHistory(state)) => state,
        other => panic!("{other:?}; expected readable history"),
    }
}

fn element(root: &str, name: &str, body: &str) -> SemanticElement {
    SemanticElement {
        project_root: root.into(),
        semantic_element_id: format!("{root}:{name}"),
        semantic_source_id: "source".into(),
        path: format!("{name}.rs"),
        element_kind: "function".into(),
        name: name.into(),
        parent_element_id: None,
        start_line: None,
        end_line: None,
        lifecycle: "active".into(),
        content_fingerprint: None,
        match_evidence: None,
        revision_dependencies: vec![],
        metadata: json!({ "body": body }),
    }
}

/// Publishes four elements and one document, replacing whatever `working` held.
fn publish(local: &LocalPersistence, root: &str, body: &str) {
    let request = publication(local, root, body);
    let result = run(local, SemanticOperation::PublishRevisions(request)).unwrap();
    assert!(
        matches!(
            result,
            SemanticResult::RevisionPublication(SemanticRevisionPublicationOutcome::Accepted(_))
        ),
        "{result:?}"
    );
}

fn publication(local: &LocalPersistence, root: &str, body: &str) -> SemanticRevisionPublication {
    let state = history(local, root);
    SemanticRevisionPublication {
        operation_id: format!("{root}:{body}"),
        producer_base: None,
        project_root: root.into(),
        project_id: project_id(local, root),
        selection_id: "working".into(),
        source_context: "local".into(),
        expected: state
            .selection("working")
            .map(|head| head.expectation(&state.records))
            .unwrap_or_default(),
        structure: Some(SemanticRevisionStructure {
            partition: None,
            elements: ["a", "b", "c", "d"]
                .map(|name| element(root, name, body))
                .into(),
            relationships: vec![],
        }),
        artifacts: vec![SemanticArtifactRevisionWrite {
            checkpoint: false,
            media_type: "text/markdown".into(),
            artifact: SemanticArtifact {
                artifact_id: format!("{root}:document"),
                semantic_element_id: format!("{root}:a"),
                artifact_kind: "document".into(),
                title: "Document".into(),
                content: Some(format!("{body} text")),
                content_ref: None,
                searchable_text: None,
                content_size_bytes: None,
                dependencies: vec![],
                metadata: json!({}),
            },
        }],
        removed_artifact_ids: vec![],
        source_anchor: None,
    }
}

/// Empties `working`, as removing a project from Lumvise does.
fn remove(local: &LocalPersistence, root: &str) {
    let state = history(local, root);
    let selection = &state.selection("working").unwrap().selection;
    run(
        local,
        SemanticOperation::SelectRevisions(SemanticRevisionSelectionUpdate {
            operation_id: format!("remove:{root}"),
            project_root: root.into(),
            project_id: state.project_id.clone(),
            selection_id: "working".into(),
            source_context: selection.source_context.clone(),
            expected_generation: selection.generation,
            artifact_edits: Default::default(),
            mode: selection.mode,
            records: vec![],
            connection_ids: vec![],
            source_anchor: None,
        }),
    )
    .unwrap();
}

fn delete(local: &LocalPersistence, root: &str) -> Result<RemovedProjectHistoryDeletion> {
    match run(
        local,
        SemanticOperation::DeleteRemovedProjectHistory {
            project_root: root.into(),
            project_id: project_id(local, root),
        },
    )? {
        SemanticResult::RemovedProjectHistoryDeletion(progress) => Ok(progress),
        other => panic!("{other:?}; expected deletion progress"),
    }
}

fn delete_all(local: &LocalPersistence, root: &str) {
    let finished = (0..100).any(|_| delete(local, root).unwrap().remaining_rows == 0);
    assert!(finished, "the deletion of `{root}` never ends");
}

fn removed_projects(local: &LocalPersistence) -> Vec<RemovedProject> {
    match run(local, SemanticOperation::RemovedProjects) {
        Ok(SemanticResult::RemovedProjects(projects)) => projects,
        other => panic!("{other:?}; expected removed projects"),
    }
}

fn blob_count(local: &LocalPersistence) -> i64 {
    let sql = local.core.conn.read_conn();
    sql.query_row("SELECT count(*) FROM artifact_blobs", [], |row| row.get(0))
        .unwrap()
}

/// Two projects with the same content and history; the first one is removed.
fn fixture(local: &LocalPersistence) {
    for root in [REMOVED, KEPT] {
        publish(local, root, "first");
        publish(local, root, "second");
    }
    remove(local, REMOVED);
}

#[test]
fn deletes_a_removed_project_in_readable_steps_and_nothing_else() {
    let local = LocalPersistence::in_memory().unwrap();
    let accepted = publication(&local, REMOVED, "first");
    fixture(&local);
    let mut kept = history(&local, KEPT);
    let blobs = blob_count(&local);
    let [listed] = removed_projects(&local).try_into().unwrap();
    assert_eq!(listed.project_root, REMOVED);

    let started = delete(&local, REMOVED).unwrap();
    assert_eq!(
        (started.deleted_rows, started.remaining_rows),
        (0, listed.stored_rows)
    );
    let refused = |request| {
        let error = run(&local, SemanticOperation::PublishRevisions(request)).unwrap_err();
        assert!(
            error.to_string().contains("finish that deletion"),
            "{error}"
        );
    };
    // Its stored receipt must not claim content that is going away.
    refused(accepted);
    let (mut deleted, mut batches) = (0, 0);
    loop {
        let progress = delete(&local, REMOVED).unwrap();
        // Between two batches the project must read as removed, never as live again.
        assert!(
            history(&local, REMOVED)
                .selection("working")
                .is_none_or(|head| head.records.is_empty())
        );
        deleted += progress.deleted_rows;
        batches += 1;
        assert!(progress.deleted_rows > 0 && batches < 100);
        if progress.remaining_rows == 0 {
            break;
        }
        refused(publication(&local, REMOVED, "third"));
        assert_eq!(
            removed_projects(&local)[0].stored_rows,
            progress.remaining_rows
        );
    }
    assert_eq!(deleted, listed.stored_rows);
    assert!(removed_projects(&local).is_empty());
    assert_eq!(delete(&local, REMOVED).unwrap().deleted_rows, 0);
    assert_eq!(blob_count(&local) * 2, blobs);
    let after = history(&local, KEPT);
    kept.commit_version = after.commit_version;
    assert_eq!(after, kept);

    // The folder can be imported again like a new one.
    publish(&local, REMOVED, "first");
    assert_eq!(history(&local, REMOVED).records.len(), 5);
}

#[test]
fn refuses_projects_in_use_and_other_storage() {
    let local = LocalPersistence::in_memory().unwrap();
    fixture(&local);
    let before = (history(&local, KEPT), history(&local, REMOVED));
    assert!(
        delete(&local, KEPT)
            .unwrap_err()
            .to_string()
            .contains("in use")
    );
    let wrong_id = SemanticOperation::DeleteRemovedProjectHistory {
        project_root: REMOVED.into(),
        project_id: project_id(&local, KEPT),
    };
    assert!(run(&local, wrong_id).is_err());
    // Resolves to the same stored project ID, but names no stored rows.
    assert!(delete(&local, "/removed/").is_err());
    assert!(delete(&local, "mcp-space://authority/domain").is_err());
    assert_eq!((history(&local, KEPT), history(&local, REMOVED)), before);
}

#[test]
fn a_version_cited_elsewhere_blocks_the_deletion() {
    let local = LocalPersistence::in_memory().unwrap();
    fixture(&local);
    let state = history(&local, REMOVED);
    let cited = state
        .records
        .iter()
        .map(|stored| stored.record.clone())
        .find(|record| record.kind == SemanticRecordKind::Element)
        .unwrap();
    run(
        &local,
        SemanticOperation::SelectRevisions(SemanticRevisionSelectionUpdate {
            operation_id: "pin".into(),
            project_root: REMOVED.into(),
            project_id: state.project_id.clone(),
            selection_id: "a-citation".into(),
            source_context: "local".into(),
            expected_generation: 0,
            artifact_edits: Default::default(),
            mode: SemanticSelectionMode::Pinned,
            records: vec![cited],
            connection_ids: vec![],
            source_anchor: None,
        }),
    )
    .unwrap();
    let before = history(&local, REMOVED);
    assert!(
        delete(&local, REMOVED)
            .unwrap_err()
            .to_string()
            .contains("in use")
    );
    assert_eq!(history(&local, REMOVED), before);
}

#[test]
fn a_row_connected_to_another_project_stops_the_deletion() {
    let local = LocalPersistence::in_memory().unwrap();
    fixture(&local);
    let storage = local.core.storage_manager();
    let storage = storage.semantic_storage();
    storage
        .graph
        .write(|graph| {
            let node = |id: &str| {
                graph
                    .find_nodes_by_property("semantic_element_id", &grafeo::Value::from(id))
                    .map(|nodes| nodes[0])
            };
            graph.create_edge_with_props(
                node(&format!("{KEPT}:b"))?,
                node(&format!("{REMOVED}:b"))?,
                "calls",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    let before = history(&local, REMOVED);
    let error = delete(&local, REMOVED).unwrap_err();
    assert!(error.to_string().contains(KEPT), "{error}");
    assert_eq!(history(&local, REMOVED), before);
    // A refused deletion leaves the project usable.
    publish(&local, REMOVED, "third");
}

#[test]
fn an_interrupted_deletion_does_not_stop_the_next_start() {
    for failed in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("project.db");
        let local = LocalPersistence::open(&path).unwrap();
        fixture(&local);
        for _ in 0..2 {
            delete(&local, REMOVED).unwrap();
        }
        {
            let sql = local.core.conn.write_conn();
            let version = begin_history_deletion(&sql).unwrap();
            if failed {
                fail_semantic_commit(&sql, version, "disk full").unwrap();
            }
        }
        drop(local);
        let local = LocalPersistence::open(&path).unwrap();
        delete_all(&local, REMOVED);
        assert!(removed_projects(&local).is_empty());
    }
}

#[test]
fn a_second_process_opening_the_database_does_not_break_a_running_deletion() {
    let local = LocalPersistence::in_memory().unwrap();
    let sql = local.core.conn.write_conn();
    let version = begin_history_deletion(&sql).unwrap();
    resolve_interrupted_history_deletions(&sql).unwrap();
    publish_semantic_commit(&sql, version).unwrap();
    published_commit_timestamp(&sql, version).unwrap();
}

#[test]
fn deletes_projects_stored_with_windows_separators_or_without_revisions() {
    let local = LocalPersistence::in_memory().unwrap();
    let windows = r"\\?\C:\work\old";
    publish(&local, windows, "first");
    remove(&local, windows);
    let legacy = "/legacy";
    project_id(&local, legacy);
    for elements in [vec![element(legacy, "a", "first")], vec![]] {
        let operation = SemanticOperation::SyncStructure {
            project_root: legacy.into(),
            elements,
            relationships: vec![],
        };
        run(&local, operation).unwrap();
    }
    let mut listed = removed_projects(&local);
    listed.sort_by_key(|project| project.project_root.clone());
    let roots = listed.iter().map(|project| project.project_root.as_str());
    assert_eq!(roots.collect::<Vec<_>>(), [legacy, windows]);
    for root in [legacy, windows] {
        assert_eq!(delete(&local, root).unwrap().deleted_rows, 0);
        delete_all(&local, root);
    }
    assert!(removed_projects(&local).is_empty());
}
