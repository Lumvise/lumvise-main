//! Saves that changed nothing can be deleted without changing any answer about the project.
mod common;
use common::*;
use lumvise_semantic_revisions::*;

fn save(project: &mut ProjectFixture, id: &str, body: &str, anchor: Option<&str>) {
    let mut request = project.edit(id, vec![element("a", "a.rs", body)]);
    request.source_anchor = anchor.map(|revision| SemanticSourceAnchor {
        canonical_remote: None,
        revision: revision.into(),
        dirty: false,
    });
    project.publish(&request);
}

/// Generations: 1 first, 2 to 4 unchanged, 5 changed, 6 unchanged, 7 a new commit, 8 the newest.
fn saved_project() -> ProjectFixture {
    let mut project = ProjectFixture::new();
    for (id, body, anchor) in [
        ("1", "A1", None),
        ("2", "A1", None),
        ("3", "A1", None),
        ("4", "A1", None),
        ("5", "A2", None),
        ("6", "A2", None),
        ("7", "A2", Some("commit-7")),
        ("8", "A2", Some("commit-7")),
    ] {
        save(&mut project, id, body, anchor);
    }
    project
}

/// Applies batches as an adapter does and reports what they deleted.
fn delete(state: &mut SemanticRevisionState, limit: usize) -> (Vec<String>, Vec<i64>) {
    let (mut operations, mut generations) = (vec![], vec![]);
    loop {
        let batch = state.unchanged_history_batch(limit);
        state
            .accepted_operations
            .retain(|operation| !batch.operations.contains(&operation.receipt.operation_id));
        state.selection_history.retain(|delta| {
            let selection = &delta.selection;
            !batch
                .generations
                .contains(&(selection.selection_id.clone(), selection.generation))
        });
        for marked in batch.marked {
            let stored = state
                .selection_history
                .iter_mut()
                .find(|delta| delta.selection == marked.selection);
            *stored.unwrap() = marked;
        }
        // Every state between two batches is a valid project.
        state.validate_archive_state().unwrap();
        operations.extend(batch.operations);
        generations.extend(batch.generations.into_iter().map(|(_, number)| number));
        if batch.remaining == 0 {
            return (operations, generations);
        }
    }
}

fn delete_plan(state: &SemanticRevisionState) -> (Vec<String>, Vec<i64>) {
    let operations = state.unchanged_history_batch(100).operations;
    let mut state = state.clone();
    state.accepted_operations.clear();
    let generations = state.unchanged_history_batch(100).generations;
    let numbers = generations.into_iter().map(|(_, number)| number).collect();
    (operations, numbers)
}

#[test]
fn deleting_unchanged_saves_keeps_every_answer_and_the_next_save() {
    for limit in [1, 2, 100] {
        let mut project = saved_project();
        let before = project.state.clone();
        let deleted = delete(&mut project.state, limit);
        assert_eq!(deleted.0, ["2", "3", "4", "6"]);
        assert_eq!(deleted.1, [2, 3, 4, 6]);
        for generation in 1..=8 {
            let at = |state: &SemanticRevisionState| {
                let found = state
                    .selection_at_generation("working", generation)
                    .unwrap();
                found.map(|head| (head.records, head.connection_ids))
            };
            assert!(at(&before).is_some());
            assert_eq!(at(&project.state), at(&before), "generation {generation}");
        }
        assert_eq!(
            project.state.selection_at_generation("working", 9).unwrap(),
            None
        );
        save(&mut project, "9", "A3", None);
        let head = project.state.selection("working").unwrap();
        assert_eq!(head.selection.generation, 9);
        project.state.validate_archive_state().unwrap();
    }
}

#[test]
fn a_receipt_stays_while_its_producer_pin_changed() {
    let mut project = saved_project();
    for (id, generation) in [("attach", 0), ("again", 1), ("last", 2)] {
        let mut request = project.edit(id, vec![element("a", "a.rs", "A2")]);
        request.producer_base = Some(SemanticProducerBase {
            selection_id: "producer:a".into(),
            expected_generation: generation,
        });
        project.publish(&request);
    }
    let (operations, generations) = delete(&mut project.state, 100);
    assert!(generations.contains(&9), "the shared head did not change");
    assert!(operations.contains(&"again".into()));
    assert!(!operations.contains(&"attach".into()));
}

#[test]
fn one_change_of_any_kind_keeps_the_save() {
    let changes: [fn(&mut SemanticRevisionSelectionDelta); 4] = [
        |delta| delta.added_records.push(SemanticRecordRef::element("b")),
        |delta| delta.removed_records.push(SemanticRecordRef::element("b")),
        |delta| delta.added_connection_ids.push("b".into()),
        |delta| delta.removed_connection_ids.push("b".into()),
    ];
    for change in changes {
        let mut state = saved_project().state;
        change(&mut state.selection_history[2]);
        let (operations, generations) = delete_plan(&state);
        assert_eq!(generations, [2, 4, 6]);
        assert_eq!(operations, ["2", "4", "6"]);
    }
}

#[test]
fn a_receipt_that_names_a_revision_stays() {
    let mut state = saved_project().state;
    let link = SemanticRevisionLink {
        project_root: state.project_root.clone(),
        source_context: "local".into(),
        older: SemanticRecordRef::element("b"),
        newer: SemanticRecordRef::element("c"),
        created_at_ms: 1,
        commit_version: 3,
    };
    state.accepted_operations[2]
        .receipt
        .revision_links
        .push(link);
    assert_eq!(delete_plan(&state).0, ["2", "4", "6"]);
}

#[test]
fn the_newest_save_stays_when_another_selection_lost_its_start() {
    let mut state = saved_project().state;
    let mut other = state.selection_history[4..].to_vec();
    for delta in &mut other {
        delta.selection.selection_id = "z".into();
    }
    state.selection_history.truncate(4);
    state.selection_history.extend(other);
    state.accepted_operations.clear();
    let deleted = state.unchanged_history_batch(100).generations;
    assert!(!deleted.contains(&("working".into(), 4)), "{deleted:?}");
}

#[test]
fn a_lost_generation_is_reported_and_never_covered_by_a_deletion() {
    for generation in 1..=8 {
        let mut state = saved_project().state;
        state
            .selection_history
            .retain(|delta| delta.selection.generation != generation);
        assert!(state.validate_archive_state().is_err(), "{generation}");
        let batch = state.unchanged_history_batch(100);
        state.accepted_operations.clear();
        let marked = state.unchanged_history_batch(100).marked;
        for delta in batch.marked.into_iter().chain(marked) {
            let kept = delta.unchanged_since.unwrap();
            assert!(!(kept < generation && generation <= delta.previous_generation));
        }
    }
}

#[test]
fn copies_that_deleted_different_saves_still_merge() {
    let full = saved_project().state;
    let mut partly = full.clone();
    delete(&mut partly, 100);
    for (current, archived) in [(&full, &partly), (&partly, &full), (&partly, &partly)] {
        let merged = current.merge_archive(archived, 1).unwrap();
        merged.validate_archive_state().unwrap();
        assert_eq!(merged.selection("working"), full.selection("working"));
    }
}
