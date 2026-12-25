use crate::*;
use lumvise_resource_routing::InvocationControl;
use serde_json::json;

const SAVED: &str = "/saved";
const OTHER: &str = "/other";

fn run(local: &LocalPersistence, operation: SemanticOperation) -> Result<SemanticResult> {
    SemanticPersistence::execute(local, operation, &InvocationControl::sixty_seconds())
}

fn history(local: &LocalPersistence, root: &str) -> SemanticRevisionState {
    let project_root = root.into();
    match run(local, SemanticOperation::RevisionHistory { project_root }) {
        Ok(SemanticResult::RevisionHistory(state)) => state,
        other => panic!("{other:?}; expected readable history"),
    }
}

fn save(local: &LocalPersistence, root: &str, id: &str, body: &str) {
    let state = history(local, root);
    let request = SemanticRevisionPublication {
        operation_id: format!("{root}:{id}"),
        producer_base: None,
        project_root: root.into(),
        project_id: state.project_id.clone(),
        selection_id: "working".into(),
        source_context: "local".into(),
        expected: state
            .selection("working")
            .map(|head| head.expectation(&state.records))
            .unwrap_or_default(),
        structure: Some(SemanticRevisionStructure {
            partition: None,
            elements: vec![SemanticElement {
                project_root: root.into(),
                semantic_element_id: format!("{root}:a"),
                semantic_source_id: "source".into(),
                path: "a.rs".into(),
                element_kind: "function".into(),
                name: "a".into(),
                parent_element_id: None,
                start_line: None,
                end_line: None,
                lifecycle: "active".into(),
                content_fingerprint: None,
                match_evidence: None,
                revision_dependencies: vec![],
                metadata: json!({ "body": body }),
            }],
            relationships: vec![],
        }),
        artifacts: vec![],
        removed_artifact_ids: vec![],
        source_anchor: None,
    };
    let result = run(local, SemanticOperation::PublishRevisions(request)).unwrap();
    assert!(
        matches!(
            result,
            SemanticResult::RevisionPublication(SemanticRevisionPublicationOutcome::Accepted(_))
        ),
        "{result:?}"
    );
}

fn delete_batch(local: &LocalPersistence, root: &str) -> HistoryDeletion {
    let project_root = root.into();
    match run(
        local,
        SemanticOperation::DeleteUnchangedHistory { project_root },
    ) {
        Ok(SemanticResult::HistoryDeletion(progress)) => progress,
        other => panic!("{other:?}; expected deletion progress"),
    }
}

fn members_at(local: &LocalPersistence, generation: i64) -> Vec<SemanticRecordRef> {
    match run(
        local,
        SemanticOperation::RevisionSelectionAt {
            project_root: SAVED.into(),
            selection_id: "working".into(),
            generation,
        },
    ) {
        Ok(SemanticResult::RevisionMembership(Some(head))) => head.records,
        other => panic!("{other:?}; expected generation {generation}"),
    }
}

#[test]
fn deletes_only_the_saves_of_one_project_that_changed_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("lumvise.db");
    let local = LocalPersistence::open(&path).unwrap();
    for root in [SAVED, OTHER] {
        for (id, body) in ["A", "A", "A", "A", "B", "B", "B"].iter().enumerate() {
            save(&local, root, &(id + 1).to_string(), body);
        }
    }
    let other = history(&local, OTHER);
    let before = history(&local, SAVED);
    let members = (1..=7).map(|at| members_at(&local, at)).collect::<Vec<_>>();

    // Generations 2, 3, 4 and 6 with their receipts, in batches of two.
    let mut remaining = vec![];
    loop {
        let progress = delete_batch(&local, SAVED);
        remaining.push(progress.remaining_rows);
        history(&local, SAVED).validate_archive_state().unwrap();
        if progress.remaining_rows == 0 {
            break;
        }
        assert_eq!(progress.deleted_rows, 2);
    }
    assert_eq!(remaining, [6, 4, 2, 0]);
    assert_eq!(delete_batch(&local, SAVED).deleted_rows, 0);

    drop(local);
    let local = LocalPersistence::open(&path).unwrap();
    let after = history(&local, SAVED);
    let generations = after.selection_history.iter();
    assert_eq!(
        generations
            .map(|delta| delta.selection.generation)
            .collect::<Vec<_>>(),
        [1, 5, 7]
    );
    assert_eq!(after.accepted_operations.len(), 3);
    assert_eq!(after.records, before.records);
    assert_eq!(after.selections, before.selections);
    assert_eq!(
        (1..=7).map(|at| members_at(&local, at)).collect::<Vec<_>>(),
        members
    );
    let untouched = history(&local, OTHER);
    assert_eq!(untouched.selection_history, other.selection_history);
    assert_eq!(untouched.accepted_operations, other.accepted_operations);
    save(&local, SAVED, "8", "C");
}
