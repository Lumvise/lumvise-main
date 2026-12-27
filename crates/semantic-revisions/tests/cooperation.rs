//! Public policy conformance used by every native and gateway adapter.
use lumvise_contracts::{ArtifactDependency, ArtifactDependencyTarget};
use lumvise_semantic_revisions::*;
use serde_json::json;
use std::collections::BTreeSet;

mod common;
use common::*;

#[test]
fn exact_old_body_survives_updates_and_old_parser_ids_find_the_accepted_successor() {
    let mut project = ProjectFixture::new();
    project.initial();
    let original = project
        .state
        .resolve(&SemanticRecordRef::element("a"))
        .unwrap()
        .body;
    let request = project.edit(
        "second",
        vec![element("a", "a.rs", "A2"), element("b", "b.rs", "B1")],
    );
    let receipt = project.publish(&request);
    let second = accepted_id(&receipt, "a");
    assert_ne!(second, "a");
    assert_eq!(
        project
            .state
            .resolve(&SemanticRecordRef::element("a"))
            .unwrap()
            .body,
        original
    );
    let request = project.edit(
        "unchanged",
        vec![element("a", "a.rs", "A2"), element("b", "b.rs", "B1")],
    );
    assert_eq!(accepted_id(&project.publish(&request), "a"), second);
    let request = project.edit(
        "revert",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    let reverted = accepted_id(&project.publish(&request), "a");
    assert_ne!(reverted, "a");
    assert_ne!(reverted, second);
}

#[test]
fn disjoint_instances_preserve_both_edits_and_overlapping_stale_writers_conflict() {
    let mut project = ProjectFixture::new();
    project.initial();
    let mut first = project.edit("first", vec![element("a", "a.rs", "A2")]);
    path_edit(&mut first, "a.rs");
    let mut second = project.edit("second", vec![element("b", "b.rs", "B2")]);
    path_edit(&mut second, "b.rs");
    let mut stale = first.clone();
    stale.operation_id = "stale".into();
    project.publish(&first);
    project.publish(&second);
    assert_eq!(
        project
            .selected()
            .elements
            .iter()
            .map(|element| element.metadata["body"].as_str().unwrap())
            .collect::<BTreeSet<_>>(),
        ["A2", "B2"].into_iter().collect()
    );
    let conflict = project.plan(&stale);
    assert!(matches!(
        conflict.outcome,
        SemanticRevisionPublicationOutcome::Conflict(_)
    ));
    assert!(conflict.records.is_empty());
}

#[test]
fn retry_after_a_lost_acknowledgement_returns_the_identical_receipt() {
    let mut project = ProjectFixture::new();
    project.initial();
    let request = project.edit("lost-ack", vec![element("a", "a.rs", "A2")]);
    let receipt = project.publish(&request);
    let before = project.state.clone();
    assert_eq!(project.publish(&request), receipt);
    assert_eq!(project.state, before);
    let mut changed = request;
    changed.structure.as_mut().unwrap().elements[0].name = "different".into();
    let error = project
        .state
        .plan_publication(&changed, &timestamp(5000), project.state.commit_version + 1)
        .unwrap_err();
    assert!(error.to_string().contains("identical content"));
}

#[test]
fn deleting_an_edge_changes_the_selection_even_when_both_endpoint_ids_stay() {
    let mut project = ProjectFixture::new();
    let mut request = project.edit(
        "initial",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    let edge = SemanticRelationship {
        project_root: ROOT.into(),
        source_element_id: "a".into(),
        target_element_id: "b".into(),
        relationship_kind: "calls".into(),
        label: "calls".into(),
        metadata: json!({}),
    };
    request.structure.as_mut().unwrap().relationships = vec![edge.clone(), edge];
    project.publish(&request);
    assert_eq!(project.selected().connections.len(), 2);
    let request = project.edit(
        "delete-edges",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    project.publish(&request);
    assert!(project.selected().connections.is_empty());
    assert_eq!(
        project
            .selected()
            .elements
            .iter()
            .map(|element| element.semantic_element_id.as_str())
            .collect::<Vec<_>>(),
        vec!["a", "b"]
    );
}

#[test]
fn accepted_source_updates_inherit_artifact_attachment_without_rewriting_its_body() {
    let mut project = ProjectFixture::new();
    project.initial();
    let mut request = project.edit(
        "artifact",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    let original = artifact("note", "a", "A note");
    let expected = SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: original.clone(),
        media_type: "text/plain".into(),
    }
    .stored_artifact(PROJECT_ID)
    .unwrap();
    request.artifacts.push(SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: original.clone(),
        media_type: "text/plain".into(),
    });
    project.publish(&request);
    let request = project.edit(
        "advance",
        vec![element("a", "a.rs", "A2"), element("b", "b.rs", "B1")],
    );
    let receipt = project.publish(&request);
    let newer = accepted_id(&receipt, "a");
    assert_eq!(
        project
            .state
            .resolve(&SemanticRecordRef::artifact("note"))
            .unwrap()
            .body,
        SemanticRevisionBody::Artifact(expected)
    );
    assert!(
        project
            .state
            .associations
            .iter()
            .any(|association| association.artifact_id == "note"
                && association.semantic_element_id == newer
                && association.inherited)
    );
    let receipt = project.collect();
    assert!(
        receipt
            .pruned_records
            .contains(&SemanticRecordRef::element("a"))
    );
    assert_eq!(
        project
            .state
            .resolve(&SemanticRecordRef::element("a"))
            .unwrap()
            .body,
        SemanticRevisionBody::Pruned
    );
    assert_eq!(
        project
            .state
            .resolve(&SemanticRecordRef::element("a"))
            .unwrap()
            .successors[0]
            .newer
            .record_id,
        newer
    );
}

#[test]
fn required_evidence_keeps_the_exact_older_body_after_contextual_attachment_advances() {
    let mut project = ProjectFixture::new();
    project.initial();
    let mut request = project.edit(
        "artifact",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    let mut note = artifact("note", "a", "Required evidence");
    note.dependencies.push(ArtifactDependency {
        target: ArtifactDependencyTarget::SemanticElement {
            semantic_element_id: "a".into(),
        },
    });
    request.artifacts.push(SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: note,
        media_type: "text/plain".into(),
    });
    project.publish(&request);
    let request = project.edit(
        "advance",
        vec![element("a", "a.rs", "A2"), element("b", "b.rs", "B1")],
    );
    project.publish(&request);
    assert!(
        !project
            .collect()
            .pruned_records
            .contains(&SemanticRecordRef::element("a"))
    );
    assert!(matches!(
        project
            .state
            .resolve(&SemanticRecordRef::element("a"))
            .unwrap()
            .body,
        SemanticRevisionBody::Element(_)
    ));
}

#[test]
fn unrooted_artifact_cycles_are_collectable_and_shared_blobs_survive_a_retained_revision() {
    let mut project = ProjectFixture::new();
    project.initial();
    let mut request = project.edit(
        "cycle",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    for (id, other) in [("x", "y"), ("y", "x")] {
        let mut note = artifact(id, "a", id);
        note.content = None;
        note.content_ref = Some("blob:shared".into());
        note.dependencies.push(ArtifactDependency {
            target: ArtifactDependencyTarget::Artifact {
                edit_version: None,
                artifact_id: other.into(),
            },
        });
        request.artifacts.push(SemanticArtifactRevisionWrite {
            checkpoint: false,
            artifact: note,
            media_type: "text/plain".into(),
        });
    }
    let mut retained = artifact("retained", "a", "Retained");
    retained.content = None;
    retained.content_ref = Some("blob:shared".into());
    request.artifacts.push(SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: retained,
        media_type: "text/plain".into(),
    });
    project.publish(&request);
    let mut request = project.edit(
        "remove-cycle",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    request.removed_artifact_ids = vec!["x".into(), "y".into()];
    project.publish(&request);
    let receipt = project.collect();
    assert_eq!(
        receipt.pruned_records,
        vec![
            SemanticRecordRef::artifact("x"),
            SemanticRecordRef::artifact("y")
        ]
    );
    assert!(receipt.removed_blob_refs.is_empty());
}

#[test]
fn a_new_acknowledged_pin_invalidates_an_old_collection_plan_and_protects_its_body() {
    let mut project = ProjectFixture::new();
    project.initial();
    let request = project.edit(
        "advance",
        vec![element("a", "a.rs", "A2"), element("b", "b.rs", "B1")],
    );
    project.publish(&request);
    let policy = SemanticRevisionRetentionPolicy::Age {
        history_age_seconds: 1,
    };
    let stale = project
        .state
        .plan_retention("stale", &policy, 20_000)
        .unwrap();
    assert!(stale.records.contains(&SemanticRecordRef::element("a")));
    let pin = SemanticRevisionSelectionUpdate {
        artifact_edits: Default::default(),
        operation_id: "pin".into(),
        project_root: ROOT.into(),
        project_id: PROJECT_ID.into(),
        selection_id: "public".into(),
        source_context: "git:main".into(),
        expected_generation: 0,
        mode: SemanticSelectionMode::Pinned,
        records: vec![SemanticRecordRef::element("a")],
        connection_ids: vec![],
        source_anchor: None,
    };
    let plan = project
        .state
        .plan_selection(&pin, &timestamp(3000), project.state.commit_version + 1)
        .unwrap();
    project.state.apply_publication(plan).unwrap();
    assert!(
        project
            .state
            .apply_retention(&stale, &policy, 20_000, project.state.commit_version + 1)
            .is_err()
    );
    assert!(
        !project
            .collect()
            .pruned_records
            .contains(&SemanticRecordRef::element("a"))
    );
}

#[test]
fn adoption_preserves_existing_record_ids_payloads_and_connections() {
    let elements = vec![element("a", "a.rs", "A1")];
    let note = artifact("note", "a", "Existing note");
    let state = SemanticRevisionState::adopt(
        ROOT,
        PROJECT_ID,
        "working",
        "git:main",
        elements.clone(),
        vec![note.clone()],
        vec![],
        9,
        1000,
    )
    .unwrap();
    let selected = state.snapshot("working", "time").unwrap().unwrap();
    assert_eq!(selected.elements, elements);
    assert_eq!(selected.artifacts, vec![note]);
    assert_eq!(state.commit_version, 9);
}

#[test]
fn parent_revision_changes_remap_children_and_unchanged_reindex_keeps_containment() {
    let mut project = ProjectFixture::new();
    let parent = element("parent", "a.rs", "parent 1");
    let mut child = element("child", "a.rs", "child");
    child.parent_element_id = Some("parent".into());
    let request = project.edit("parents", vec![parent.clone(), child.clone()]);
    project.publish(&request);
    assert_eq!(project.selected().connections.len(), 1);
    let request = project.edit("unchanged-parents", vec![parent, child.clone()]);
    project.publish(&request);
    assert_eq!(project.selected().connections.len(), 1);
    let request = project.edit(
        "changed-parent",
        vec![element("parent", "a.rs", "parent 2"), child],
    );
    let receipt = project.publish(&request);
    let parent_id = accepted_id(&receipt, "parent");
    let child_id = accepted_id(&receipt, "child");
    assert_ne!(parent_id, "parent");
    assert_ne!(child_id, "child");
    let selected = project.selected();
    assert_eq!(
        selected
            .elements
            .iter()
            .find(|element| element.semantic_element_id == child_id)
            .unwrap()
            .parent_element_id
            .as_ref(),
        Some(&parent_id)
    );
    assert_eq!(
        selected.connections[0].relationship.source_element_id,
        parent_id
    );
    assert_eq!(
        selected.connections[0].relationship.target_element_id,
        child_id
    );
}

#[test]
fn working_selection_accepts_deletions_while_pins_and_other_contexts_keep_exact_ids() {
    let mut project = ProjectFixture::new();
    project.initial();
    for (id, context, mode) in [
        ("pinned", "git:main", SemanticSelectionMode::Pinned),
        (
            "other-branch",
            "git:other",
            SemanticSelectionMode::FollowAccepted,
        ),
    ] {
        let update = SemanticRevisionSelectionUpdate {
            artifact_edits: Default::default(),
            operation_id: format!("select-{id}"),
            project_root: ROOT.into(),
            project_id: PROJECT_ID.into(),
            selection_id: id.into(),
            source_context: context.into(),
            expected_generation: 0,
            mode,
            records: project.selected().expectation.records,
            connection_ids: vec![],
            source_anchor: None,
        };
        let plan = project
            .state
            .plan_selection(&update, &timestamp(2000), project.state.commit_version + 1)
            .unwrap();
        project.state.apply_publication(plan).unwrap();
    }
    let request = project.edit("delete-a", vec![element("b", "b.rs", "B2")]);
    project.publish(&request);
    let current = project.selected();
    assert_eq!(current.elements.len(), 1);
    assert_eq!(current.elements[0].metadata["body"], "B2");
    assert_eq!(
        project
            .state
            .snapshot("pinned", "time")
            .unwrap()
            .unwrap()
            .elements
            .len(),
        2
    );
    let other = project
        .state
        .snapshot("other-branch", "time")
        .unwrap()
        .unwrap();
    assert!(
        other
            .elements
            .iter()
            .any(|element| element.semantic_element_id == "a")
    );
    assert!(
        other
            .elements
            .iter()
            .any(|element| element.semantic_element_id == "b")
    );
}

#[test]
fn a_delayed_sweep_uses_its_fenced_cutoff_and_stale_pruned_scopes_still_conflict() {
    let mut project = ProjectFixture::new();
    project.initial();
    let mut stale = project.edit(
        "stale-a",
        vec![element("new-a", "a.rs", "stale resurrection")],
    );
    path_edit(&mut stale, "a.rs");
    let request = project.edit("remove-a", vec![element("b", "b.rs", "B1")]);
    project.publish(&request);
    let policy = SemanticRevisionRetentionPolicy::Age {
        history_age_seconds: 1,
    };
    let plan = project
        .state
        .plan_retention("delayed", &policy, 20_000)
        .unwrap();
    project
        .state
        .apply_retention(&plan, &policy, 21_000, project.state.commit_version + 1)
        .unwrap();
    assert!(matches!(
        project.plan(&stale).outcome,
        SemanticRevisionPublicationOutcome::Conflict(_)
    ));
}

#[test]
fn matching_timestamp_alone_reuses_a_body_but_changed_evidence_gets_a_new_revision() {
    let mut project = ProjectFixture::new();
    let mut source = element("a", "a.rs", "body");
    source.match_evidence = Some(SemanticMatchEvidence {
        match_confidence: 90,
        simhash_distance: Some(1),
        matched_at: "first".into(),
        precaution: None,
    });
    let request = project.edit("initial", vec![source.clone()]);
    project.publish(&request);
    source.match_evidence.as_mut().unwrap().matched_at = "later".into();
    let request = project.edit("timestamp", vec![source.clone()]);
    assert_eq!(accepted_id(&project.publish(&request), "a"), "a");
    source.match_evidence.as_mut().unwrap().match_confidence = 80;
    let request = project.edit("evidence-change", vec![source]);
    assert_ne!(accepted_id(&project.publish(&request), "a"), "a");
}

#[test]
fn an_idempotent_retry_accepts_reordered_metadata_keys_across_native_and_wasm_builds() {
    let mut project = ProjectFixture::new();
    let mut source = element("a", "a.rs", "body");
    source.metadata = serde_json::from_str(r#"{"z":2,"a":{"y":4,"b":3}}"#).unwrap();
    let request = project.edit("same-operation", vec![source]);
    let receipt = project.publish(&request);
    let mut reordered = request;
    reordered.structure.as_mut().unwrap().elements[0].metadata =
        serde_json::from_str(r#"{"a":{"b":3,"y":4},"z":2}"#).unwrap();
    assert_eq!(project.publish(&reordered), receipt);
}

#[test]
fn artifact_edits_preserve_the_source_anchor_and_unanchored_source_changes_mark_it_dirty() {
    let mut project = ProjectFixture::new();
    let mut initial = project.edit("initial", vec![element("a", "a.rs", "A1")]);
    let anchor = SemanticSourceAnchor {
        revision: "commit-1".into(),
        canonical_remote: Some("https://example.invalid/project.git".into()),
        dirty: false,
    };
    initial.source_anchor = Some(anchor.clone());
    project.publish(&initial);
    let mut note_edit = project.edit("artifact", vec![]);
    note_edit.structure = None;
    note_edit.artifacts.push(SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: artifact("note", "a", "Note"),
        media_type: "text/plain".into(),
    });
    project.publish(&note_edit);
    assert_eq!(project.selected().selection.source_anchor, Some(anchor));
    let source_edit = project.edit("watcher-edit", vec![element("a", "a.rs", "A2")]);
    project.publish(&source_edit);
    assert!(project.selected().selection.source_anchor.unwrap().dirty);
}

#[test]
fn accepted_selection_replays_after_release_and_collection_without_restoring_the_pin() {
    let mut project = ProjectFixture::new();
    project.initial();
    let pin = SemanticRevisionSelectionUpdate {
        artifact_edits: Default::default(),
        operation_id: "old-pin".into(),
        project_root: ROOT.into(),
        project_id: PROJECT_ID.into(),
        selection_id: "pin".into(),
        source_context: "git:main".into(),
        expected_generation: 0,
        mode: SemanticSelectionMode::Pinned,
        records: vec![SemanticRecordRef::element("a")],
        connection_ids: vec![],
        source_anchor: None,
    };
    let plan = project
        .state
        .plan_selection(&pin, &timestamp(3000), project.state.commit_version + 1)
        .unwrap();
    let accepted = project.state.apply_publication(plan).unwrap();
    let edit = project.edit("replace-a", vec![element("a", "a.rs", "A2")]);
    project.publish(&edit);
    let release = SemanticRevisionSelectionUpdate {
        artifact_edits: Default::default(),
        operation_id: "release-pin".into(),
        expected_generation: 1,
        records: vec![],
        ..pin.clone()
    };
    let plan = project
        .state
        .plan_selection(&release, &timestamp(4000), project.state.commit_version + 1)
        .unwrap();
    project.state.apply_publication(plan).unwrap();
    assert!(
        project
            .collect()
            .pruned_records
            .contains(&SemanticRecordRef::element("a"))
    );
    let before = project.state.clone();
    let replay = project
        .state
        .plan_selection(&pin, &timestamp(30_000), project.state.commit_version + 1)
        .unwrap();
    assert_eq!(project.state.apply_publication(replay).unwrap(), accepted);
    assert_eq!(project.state, before);
}

#[test]
fn duplicate_followers_are_rejected_and_connection_changes_mark_the_source_anchor_dirty() {
    let mut project = ProjectFixture::new();
    let mut initial = project.edit(
        "initial",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    initial.source_anchor = Some(SemanticSourceAnchor {
        revision: "commit-1".into(),
        canonical_remote: None,
        dirty: false,
    });
    project.publish(&initial);
    let head = project.selected();
    let follower = SemanticRevisionSelectionUpdate {
        artifact_edits: Default::default(),
        operation_id: "follow".into(),
        project_root: ROOT.into(),
        project_id: PROJECT_ID.into(),
        selection_id: "follower".into(),
        source_context: "git:main".into(),
        expected_generation: 0,
        mode: SemanticSelectionMode::FollowAccepted,
        records: head.expectation.records,
        connection_ids: head.expectation.connection_ids,
        source_anchor: head.selection.source_anchor,
    };
    assert!(
        project
            .state
            .plan_selection(
                &follower,
                &timestamp(3000),
                project.state.commit_version + 1
            )
            .is_err()
    );
    let mut edit = project.edit(
        "advance",
        vec![element("a", "a.rs", "A2"), element("b", "b.rs", "B1")],
    );
    edit.source_anchor = Some(SemanticSourceAnchor {
        revision: "commit-2".into(),
        canonical_remote: None,
        dirty: false,
    });
    project.publish(&edit);
    assert_eq!(
        project.selected().selection.source_anchor,
        edit.source_anchor
    );
    let mut edge_edit = project.edit("edge-change", project.selected().elements);
    let ids = &edge_edit.structure.as_ref().unwrap().elements;
    let connection = SemanticRelationship {
        project_root: ROOT.into(),
        source_element_id: ids[0].semantic_element_id.clone(),
        target_element_id: ids[1].semantic_element_id.clone(),
        relationship_kind: "calls".into(),
        label: "calls".into(),
        metadata: json!({}),
    };
    edge_edit.structure.as_mut().unwrap().relationships = vec![connection];
    project.publish(&edge_edit);
    assert!(project.selected().selection.source_anchor.unwrap().dirty);
}

#[test]
fn membership_deltas_reconstruct_old_anchors_and_edges_after_payload_collection() {
    let mut project = ProjectFixture::new();
    let mut initial = project.edit(
        "initial",
        vec![element("a", "a.rs", "A1"), element("b", "b.rs", "B1")],
    );
    let anchor = SemanticSourceAnchor {
        revision: "commit-1".into(),
        canonical_remote: None,
        dirty: false,
    };
    initial.source_anchor = Some(anchor.clone());
    initial.structure.as_mut().unwrap().relationships = vec![SemanticRelationship {
        project_root: ROOT.into(),
        source_element_id: "a".into(),
        target_element_id: "b".into(),
        relationship_kind: "calls".into(),
        label: "calls".into(),
        metadata: json!({}),
    }];
    project.publish(&initial);
    let old = project.state.selection("working").unwrap().clone();
    let edge_removal = project.edit("remove-edge", project.selected().elements);
    project.publish(&edge_removal);
    let delta = &project.state.selection_history[1];
    assert!(delta.added_records.is_empty());
    assert!(delta.removed_records.is_empty());
    assert_eq!(delta.removed_connection_ids, old.connection_ids);
    let changed = project.edit("new-source", vec![element("a", "a.rs", "A2")]);
    project.publish(&changed);
    project.collect();
    assert!(matches!(
        project
            .state
            .resolve(&SemanticRecordRef::element("a"))
            .unwrap()
            .body,
        SemanticRevisionBody::Pruned
    ));
    assert_eq!(
        project.state.selection_at_generation("working", 1).unwrap(),
        Some(old.clone())
    );
    assert_eq!(
        project
            .state
            .selection_for_source_anchor("working", &anchor)
            .unwrap(),
        Some(old)
    );
    assert_eq!(project.state.connections.len(), 1);
    let pin = SemanticRevisionSelectionUpdate {
        artifact_edits: Default::default(),
        operation_id: "restore-pruned".into(),
        project_root: ROOT.into(),
        project_id: PROJECT_ID.into(),
        selection_id: "historical".into(),
        source_context: "git:main".into(),
        expected_generation: 0,
        mode: SemanticSelectionMode::Pinned,
        records: vec![SemanticRecordRef::element("a")],
        connection_ids: vec![],
        source_anchor: Some(anchor),
    };
    assert!(
        project
            .state
            .plan_selection(&pin, &timestamp(30_000), project.state.commit_version + 1)
            .is_err()
    );
}

#[test]
fn broken_membership_history_never_silently_selects_different_content() {
    let mut project = ProjectFixture::new();
    project.initial();
    let head = project.state.selection("working").unwrap();
    let mut delta =
        SemanticRevisionSelectionDelta::between(None, head, project.state.commit_version);
    delta.previous_generation = 9;
    assert!(delta.apply_to(None).is_err());
    delta.previous_generation = 0;
    delta
        .removed_records
        .push(SemanticRecordRef::element("missing"));
    assert!(delta.apply_to(None).is_err());
    delta.removed_records.clear();
    delta.added_records.push(delta.added_records[0].clone());
    assert!(delta.apply_to(None).is_err());
}

/// A project of ordinary size, saved often: every version removes one element and adds another.
#[test]
fn a_long_history_is_read_without_copying_the_project_per_version() {
    const ELEMENTS: i64 = 30_000;
    const VERSIONS: i64 = 4_000;
    let member = |index: i64| SemanticRecordRef::element(&format!("{index:06}"));
    let mut project = ProjectFixture::new();
    project.initial();
    let mut first = project.state.selection("working").unwrap().clone();
    first.records = (0..ELEMENTS).map(member).collect();
    let head_at = |generation: i64| {
        let mut head = first.clone();
        head.selection.generation = generation;
        head.records = (generation - 1..ELEMENTS + generation - 1)
            .map(member)
            .collect();
        head
    };
    let seed = SemanticRevisionSelectionDelta::between(None, &first, project.state.commit_version);
    project.state.selection_history = std::iter::once(seed.clone())
        .chain((2..=VERSIONS).map(|generation| {
            let mut selection = seed.selection.clone();
            selection.generation = generation;
            SemanticRevisionSelectionDelta {
                selection,
                previous_generation: generation - 1,
                commit_version: seed.commit_version,
                added_records: vec![member(ELEMENTS + generation - 2)],
                removed_records: vec![member(generation - 2)],
                added_connection_ids: vec![],
                removed_connection_ids: vec![],
                unchanged_since: None,
            }
        }))
        .collect();
    let started = std::time::Instant::now();
    let read = |state: &SemanticRevisionState, generation| {
        state.selection_at_generation("working", generation)
    };
    for generation in [1, 2, VERSIONS] {
        assert_eq!(
            read(&project.state, generation).unwrap(),
            Some(head_at(generation))
        );
    }
    let elapsed = started.elapsed();
    assert!(elapsed.as_secs() < 3, "read three versions in {elapsed:?}");
    assert_eq!(read(&project.state, VERSIONS + 1).unwrap(), None);
    project.state.selection_history.remove(500);
    assert!(read(&project.state, VERSIONS).is_err());
}

#[test]
fn scoped_artifact_basis_changes_only_its_memberships_and_requires_exact_coverage() {
    let mut project = ProjectFixture::new();
    project.initial();
    let mut note_edit = project.edit("note", vec![]);
    note_edit.structure = None;
    note_edit.artifacts.push(SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: artifact("note", "a", "Scoped note"),
        media_type: "text/plain".into(),
    });
    let mut facts = project.state.clone();
    facts
        .records
        .retain(|stored| stored.record.record_id != "b");
    for head in &mut facts.selections {
        head.records.retain(|record| record.record_id != "b");
    }
    let mut basis = SemanticRevisionPublicationBasis {
        structure_coverage: SemanticRevisionStructureCoverage::None,
        artifact_ids: requested_artifact_ids(&note_edit),
        facts,
    };
    let plan = basis
        .plan_publication(
            &note_edit,
            &timestamp(3000),
            project.state.commit_version + 1,
        )
        .unwrap();
    let complete = project.plan(&note_edit);
    assert_eq!(plan.selection_deltas, complete.selection_deltas);
    project.state.apply_publication(plan).unwrap();
    assert!(
        project
            .state
            .selection("working")
            .unwrap()
            .records
            .contains(&SemanticRecordRef::element("b"))
    );
    assert_eq!(
        project
            .state
            .records
            .iter()
            .find(|stored| stored.record.record_id == "b")
            .unwrap()
            .unselected_at_ms,
        None
    );
    basis.artifact_ids.clear();
    assert!(
        basis
            .plan_publication(
                &note_edit,
                &timestamp(3000),
                project.state.commit_version + 1
            )
            .is_err()
    );
}

/// An element as the indexer sends it: its ID is its place, the print follows the content.
fn at(place: &str, body: &str, print: &str) -> SemanticElement {
    let (path, name) = place.split_once(':').unwrap();
    let mut element = element(place, path, body);
    element.name = name.into();
    element.content_fingerprint = Some(format!("fp1:{print}"));
    element
}

// No two of these are similar, so only an ID or a place can connect them.
const FIRST: &str = "0000000000000000:aa";
const OTHER: &str = "ffffffffffffffff:bb";
const THIRD: &str = "00000000ffffffff:cc";
const FOURTH: &str = "ffffffff00000000:dd";

/// Saves these files, or the whole project without any, and returns the ID each element got.
fn save(
    project: &mut ProjectFixture,
    operation: &str,
    elements: Vec<SemanticElement>,
    files: &[&str],
) -> Vec<String> {
    let sent = elements
        .iter()
        .map(|element| element.semantic_element_id.clone())
        .collect::<Vec<_>>();
    let mut request = project.edit(operation, elements);
    if !files.is_empty() {
        request.structure.as_mut().unwrap().partition = Some(SemanticPartition {
            project_root: ROOT.into(),
            replace_paths: files.iter().map(|file| (*file).into()).collect(),
            provider_instance_id: None,
        });
    }
    let receipt = project.publish(&request);
    sent.iter().map(|id| accepted_id(&receipt, id)).collect()
}

/// The versions right before this one.
fn earlier(project: &ProjectFixture, id: &str) -> Vec<String> {
    project
        .state
        .revision_links
        .iter()
        .filter(|link| link.newer.record_id == id)
        .map(|link| link.older.record_id.clone())
        .collect()
}

fn note(project: &mut ProjectFixture, name: &str, on: &str) {
    let mut request = project.edit(name, vec![]);
    request.structure = None;
    request.artifacts.push(SemanticArtifactRevisionWrite {
        checkpoint: false,
        artifact: artifact(name, on, name),
        media_type: "text/plain".into(),
    });
    project.publish(&request);
}

fn notes_on(project: &ProjectFixture, id: &str) -> BTreeSet<String> {
    let rows = project.selected().associations;
    let mine = rows.into_iter().filter(|row| row.semantic_element_id == id);
    mine.map(|row| row.artifact_id).collect()
}

/// The functions `f` of `a.rs`, one per line, numbered by position like the indexer does.
fn functions(prints: &[&str]) -> Vec<SemanticElement> {
    let mut functions = vec![];
    for (line, print) in prints.iter().enumerate() {
        let mut function = at("a.rs:f", &format!("line {line}"), print);
        function.start_line = Some(line as i64 + 1);
        if line > 0 {
            function.semantic_element_id = format!("a.rs:f#{}", line + 1);
        }
        functions.push(function);
    }
    functions
}

/// `a.rs:f` is now at another place; returns the ID it has there.
fn moved_to(place: &str) -> (ProjectFixture, String) {
    let mut project = ProjectFixture::new();
    save(&mut project, "first", vec![at("a.rs:f", "f", FIRST)], &[]);
    let after = vec![at(place, "f", FIRST)];
    let moved = save(&mut project, "move", after, &["a.rs", "b.rs"]);
    assert_eq!(earlier(&project, &moved[0]), ["a.rs:f"]);
    (project, moved[0].clone())
}

#[test]
fn something_new_at_the_old_place_of_a_moved_element_starts_its_own_history() {
    for place in ["b.rs:f", "a.rs:g"] {
        for (body, print) in [("new", OTHER), ("f", FIRST)] {
            let (mut project, moved) = moved_to(place);
            let mut inside = at("a.rs:inside", "inside", THIRD);
            inside.parent_element_id = Some("a.rs:f".into());
            let all = vec![at("a.rs:f", body, print), inside, at(place, "f2", FIRST)];
            let ids = save(&mut project, "all at once", all, &[]);
            assert!(earlier(&project, &ids[0]).is_empty(), "{place} {body}");
            assert_eq!(earlier(&project, &ids[2]), [moved], "{place} {body}");
            let selected = project.selected().elements;
            let parents = selected
                .iter()
                .filter_map(|row| row.parent_element_id.as_ref());
            assert_eq!(parents.collect::<Vec<_>>(), [&ids[0]], "{place} {body}");
        }
    }
    for (body, print) in [("new", OTHER), ("f", FIRST)] {
        let (mut project, moved) = moved_to("b.rs:f");
        let new = save(
            &mut project,
            "new",
            vec![at("a.rs:f", body, print)],
            &["a.rs"],
        );
        assert!(earlier(&project, &new[0]).is_empty(), "{body}");
        assert!(new[0] != "a.rs:f" && new[0] != moved, "{body}: {new:?}");
        let b = save(
            &mut project,
            "b",
            vec![at("b.rs:f", "f2", FIRST)],
            &["b.rs"],
        );
        assert_eq!(earlier(&project, &b[0]), [moved], "{body}");
        assert_eq!(project.selected().elements.len(), 2, "{body}");
    }
}

#[test]
fn an_element_rewritten_at_its_place_keeps_its_history() {
    let (mut project, moved) = moved_to("b.rs:f");
    let b = save(
        &mut project,
        "b",
        vec![at("b.rs:f", "rewritten", OTHER)],
        &["b.rs"],
    );
    assert_eq!(earlier(&project, &b[0]), [moved]);
    let new = save(
        &mut project,
        "new",
        vec![at("a.rs:f", "new", FIRST)],
        &["a.rs"],
    );
    let a = save(
        &mut project,
        "a",
        vec![at("a.rs:f", "rewritten", THIRD)],
        &["a.rs"],
    );
    assert_eq!(earlier(&project, &a[0]), new);
    // The moved file is gone now, but this is still the new one.
    let last = save(
        &mut project,
        "b is gone",
        vec![at("a.rs:f", "again", FIRST)],
        &[],
    );
    assert_eq!(earlier(&project, &last[0]), a);

    // Two methods of one name share a place, so only their content can tell which of them is which.
    let f = |id: &str, print| SemanticElement {
        semantic_element_id: id.into(),
        ..at("b.rs:f", id, print)
    };
    for (before, after, same) in [
        (
            vec![f("x", FIRST)],
            vec![f("y", OTHER), f("z", FIRST)],
            vec!["x"],
        ),
        (
            vec![f("y", OTHER), f("x", FIRST)],
            vec![f("z", FIRST)],
            vec!["x"],
        ),
        (
            vec![f("x", FIRST)],
            vec![f("y", OTHER), f("z", THIRD)],
            vec![],
        ),
        (
            vec![f("y", OTHER), f("x", FIRST)],
            vec![f("z", THIRD)],
            vec![],
        ),
    ] {
        let mut project = ProjectFixture::new();
        save(&mut project, "before", before, &[]);
        let ids = save(&mut project, "after", after, &[]);
        let continued = ids.iter().flat_map(|id| earlier(&project, id));
        assert_eq!(continued.collect::<Vec<_>>(), same);
    }
}

#[test]
fn a_file_that_comes_back_keeps_its_history_and_notes() {
    let mut project = ProjectFixture::new();
    let f = |body| vec![at("a.rs:f", body, FIRST)];
    save(&mut project, "first", f("one"), &["a.rs"]);
    note(&mut project, "early", "a.rs:f");
    let two = save(&mut project, "edit", f("two"), &["a.rs"]);
    note(&mut project, "late", "a.rs:f");
    let notes = notes_on(&project, &two[0]);
    assert_eq!(notes, ["early", "late"].map(String::from).into());

    save(&mut project, "gone", vec![], &["a.rs"]);
    let back = save(&mut project, "back", f("two"), &["a.rs"]);
    assert_eq!(back, two, "nothing changed");
    assert_eq!(notes_on(&project, &back[0]), notes);

    save(&mut project, "gone again", vec![], &["a.rs"]);
    let three = save(&mut project, "back edited", f("three"), &["a.rs"]);
    assert_eq!(earlier(&project, &three[0]), two);
    assert_eq!(notes_on(&project, &three[0]), notes);

    // Earlier releases continued a file that came back from its first version; the newest end counts.
    project.state.revision_links.last_mut().unwrap().older = SemanticRecordRef::element("a.rs:f");
    save(&mut project, "gone once more", vec![], &["a.rs"]);
    let four = save(&mut project, "back once more", f("four"), &["a.rs"]);
    assert_eq!(earlier(&project, &four[0]), three);
}

#[test]
fn the_latest_of_several_ids_of_one_element_speaks_for_it() {
    // `f` went from one file to the next. The first two are here again and the third is not.
    for gone_before in [false, true] {
        let (mut project, _) = moved_to("b.rs:f");
        let on = |file: &str| at(&format!("{file}:f"), "f", FIRST);
        let c = save(&mut project, "c", vec![on("c.rs")], &["b.rs", "c.rs"]);
        note(&mut project, "note", &c[0]);
        if gone_before {
            save(&mut project, "gone", vec![], &["c.rs"]);
        }
        let ids = save(&mut project, "back", vec![on("a.rs"), on("b.rs")], &[]);
        assert_eq!(earlier(&project, &ids[1]), c, "{gone_before}");
        assert_eq!(notes_on(&project, &ids[1]), ["note".into()].into());
        assert!(earlier(&project, &ids[0]).is_empty(), "{gone_before}");
        assert!(notes_on(&project, &ids[0]).is_empty(), "{gone_before}");
    }
    // Both functions of one name are in one place, and the second one was elsewhere in between.
    let (mut project, _) = moved_to("b.rs:f");
    let second = |print| SemanticElement {
        semantic_element_id: "a.rs:f#2".into(),
        ..at("a.rs:f", "second", print)
    };
    let both = |print| vec![at("a.rs:f", "new", OTHER), second(print)];
    let ids = save(&mut project, "back", both(FIRST), &[]);
    note(&mut project, "one", &ids[0]);
    note(&mut project, "two", &ids[1]);
    let ids = save(&mut project, "edited", both(THIRD), &[]);
    assert_eq!(notes_on(&project, &ids[0]), ["one".into()].into());
    assert_eq!(notes_on(&project, &ids[1]), ["two".into()].into());
}

#[test]
fn moved_elements_that_were_gone_come_back_with_their_notes() {
    // Another `f` took the old place. Both files vanish and return, as when the user looks at another branch.
    // Earlier releases stored the moved one under an ID to which its new place did not lead.
    for id in ["b.rs:f", "generated"] {
        let mut project = ProjectFixture::new();
        save(&mut project, "first", vec![at("a.rs:f", "f", FIRST)], &[]);
        let there = SemanticElement {
            semantic_element_id: id.into(),
            ..at("b.rs:f", "f", FIRST)
        };
        let moved = save(&mut project, "move", vec![there], &["a.rs", "b.rs"]);
        note(&mut project, "moved", &moved[0]);
        let new = || at("a.rs:f", "new", OTHER);
        save(&mut project, "new", vec![new()], &["a.rs"]);
        save(&mut project, "gone", vec![], &["a.rs", "b.rs"]);
        let both = vec![new(), at("b.rs:f", "f", FIRST)];
        let ids = save(&mut project, "back", both, &["a.rs", "b.rs"]);
        assert_eq!(ids[1], moved[0], "nothing changed");
        assert_eq!(notes_on(&project, &ids[1]), ["moved".into()].into());
        assert!(notes_on(&project, &ids[0]).is_empty());
    }

    // It moves back in two saves, the first of which only sees that the other file is gone.
    let (mut project, moved) = moved_to("b.rs:f");
    note(&mut project, "moved", &moved);
    save(&mut project, "gone", vec![], &["b.rs"]);
    let first = vec![at("a.rs:f", "f", FIRST)];
    let ids = save(&mut project, "back", first, &["a.rs"]);
    assert_eq!(earlier(&project, &ids[0]), [moved]);
    assert_eq!(notes_on(&project, &ids[0]), ["moved".into()].into());

    // Something else is at its last place by now and stays there. It is back all the same.
    let (mut project, moved) = moved_to("b.rs:f");
    save(&mut project, "gone", vec![], &["b.rs"]);
    let there = |id: &str, body, print| SemanticElement {
        semantic_element_id: id.into(),
        ..at("b.rs:f", body, print)
    };
    let other = vec![there("x", "other", OTHER)];
    let x = save(&mut project, "other", other, &["b.rs"]);
    let both = vec![at("a.rs:f", "f", FIRST), there("y", "edited", THIRD)];
    let ids = save(&mut project, "both", both, &["a.rs", "b.rs"]);
    assert_eq!(earlier(&project, &ids[0]), [moved]);
    assert_eq!(earlier(&project, &ids[1]), x);
}

#[test]
fn what_came_after_the_first_save_also_comes_back_with_its_notes() {
    // `g` is written into a known file on a branch. The user looks at the other branch and returns.
    let mut project = ProjectFixture::new();
    let inside = |place, print| SemanticElement {
        parent_element_id: Some("a.rs:file".into()),
        ..at(place, "body", print)
    };
    let main = || vec![at("a.rs:file", "f", FIRST), inside("a.rs:f", FIRST)];
    let branch = || {
        let file = at("a.rs:file", "f g", OTHER);
        vec![file, inside("a.rs:f", FIRST), inside("a.rs:g", THIRD)]
    };
    save(&mut project, "main", main(), &["a.rs"]);
    let ids = save(&mut project, "branch", branch(), &["a.rs"]);
    note(&mut project, "g", &ids[2]);
    save(&mut project, "main again", main(), &["a.rs"]);
    let ids = save(&mut project, "branch again", branch(), &["a.rs"]);
    assert_eq!(notes_on(&project, &ids[2]), ["g".into()].into());

    // A moved element returns alone, unchanged or after it was rewritten at its new place.
    for (body, print) in [("f", FIRST), ("rewritten", OTHER)] {
        let (mut project, _) = moved_to("b.rs:f");
        let there = || vec![at("b.rs:f", body, print)];
        let ids = save(&mut project, "there", there(), &["b.rs"]);
        note(&mut project, "moved", &ids[0]);
        save(&mut project, "gone", vec![], &["b.rs"]);
        assert_eq!(save(&mut project, "back", there(), &["b.rs"]), ids);
        assert_eq!(notes_on(&project, &ids[0]), ["moved".into()].into());
    }
}

#[test]
fn a_moved_element_that_moves_on_takes_its_notes_along() {
    for place in ["c.rs:f", "b.rs:g"] {
        let (mut project, moved) = moved_to("b.rs:f");
        note(&mut project, "moved", &moved);
        let both = vec![at("a.rs:f", "new", OTHER), at(place, "f", FIRST)];
        let ids = save(&mut project, "again", both, &[]);
        assert_eq!(earlier(&project, &ids[1]), [moved], "{place}");
        assert_eq!(notes_on(&project, &ids[1]), ["moved".into()].into());
        assert!(notes_on(&project, &ids[0]).is_empty(), "{place}");
    }
    // Here it is back itself, and the other one is a copy.
    let (mut project, moved) = moved_to("b.rs:f");
    note(&mut project, "moved", &moved);
    let both = vec![at("c.rs:f", "f", FIRST), at("a.rs:f", "f", FIRST)];
    let ids = save(&mut project, "back", both, &[]);
    assert_eq!(earlier(&project, &ids[1]), [moved]);
    assert_eq!(notes_on(&project, &ids[1]), ["moved".into()].into());
}

#[test]
fn what_comes_back_unchanged_is_itself_even_when_a_copy_leaves() {
    // Cut and pasted in two saves, undone in one, and done again in one.
    let mut project = ProjectFixture::new();
    let f = |file: &str| vec![at(&format!("{file}:f"), "f", FIRST)];
    let a = save(&mut project, "first", f("a.rs"), &[]);
    note(&mut project, "a", &a[0]);
    save(&mut project, "cut", vec![], &["a.rs"]);
    let c = save(&mut project, "paste", f("c.rs"), &["c.rs"]);
    note(&mut project, "c", &c[0]);
    for (file, same, name) in [("a.rs", &a, "a"), ("c.rs", &c, "c")] {
        let ids = save(&mut project, file, f(file), &["a.rs", "c.rs"]);
        assert_eq!(&ids, same);
        assert_eq!(notes_on(&project, &ids[0]), [name.into()].into());
    }
    // Something else was here before: this is the element from the other file.
    let mut project = ProjectFixture::new();
    save(&mut project, "first", vec![at("a.rs:f", "old", OTHER)], &[]);
    save(&mut project, "gone", vec![], &["a.rs"]);
    let c = save(&mut project, "other", f("c.rs"), &["c.rs"]);
    let ids = save(&mut project, "move", f("a.rs"), &["a.rs", "c.rs"]);
    assert_eq!(earlier(&project, &ids[0]), c);
}

#[test]
fn functions_of_one_name_keep_their_notes_when_their_numbers_change() {
    let mut project = ProjectFixture::new();
    let ids = save(&mut project, "first", functions(&[FIRST, OTHER]), &["a.rs"]);
    note(&mut project, "one", &ids[0]);
    note(&mut project, "two", &ids[1]);
    for (operation, prints, notes) in [
        (
            "new one above",
            vec![THIRD, FIRST, OTHER],
            vec!["", "one", "two"],
        ),
        (
            "rewritten",
            vec![THIRD, FOURTH, OTHER],
            vec!["", "one", "two"],
        ),
        (
            "trade places",
            vec![OTHER, FOURTH, THIRD],
            vec!["two", "one", ""],
        ),
        ("new one gone", vec![OTHER, FOURTH], vec!["two", "one"]),
        ("a copy", vec![OTHER, OTHER, FOURTH], vec!["two", "", "one"]),
        (
            "new one above two with the same text",
            vec![THIRD, OTHER, OTHER, FOURTH],
            vec!["", "two", "", "one"],
        ),
        (
            "the upper one of them rewritten",
            vec![THIRD, "0f0f0f0f0f0f0f0f:ee", OTHER, FOURTH],
            vec!["", "two", "", "one"],
        ),
        (
            "and back",
            vec![THIRD, OTHER, OTHER, FOURTH],
            vec!["", "two", "", "one"],
        ),
    ] {
        let ids = save(&mut project, operation, functions(&prints), &["a.rs"]);
        let found = ids.iter().map(|id| notes_on(&project, id));
        let found = found.map(|notes| Vec::from_iter(notes).join(" "));
        assert_eq!(found.collect::<Vec<_>>(), notes, "{operation}");
        let again = format!("{operation} again");
        let same = save(&mut project, &again, functions(&prints), &["a.rs"]);
        assert_eq!(same, ids, "{operation}: nothing changed");
    }

    // One that was gone comes back together with a new one.
    let mut project = ProjectFixture::new();
    save(&mut project, "first", functions(&[FIRST]), &["a.rs"]);
    note(&mut project, "one", "a.rs:f");
    save(&mut project, "gone", vec![], &["a.rs"]);
    let ids = save(&mut project, "back", functions(&[FIRST, OTHER]), &["a.rs"]);
    assert_eq!(notes_on(&project, &ids[0]), ["one".into()].into());
    assert!(notes_on(&project, &ids[1]).is_empty());
}

#[test]
fn functions_with_the_same_text_keep_their_order_in_a_renamed_file() {
    let mut project = ProjectFixture::new();
    let mut twins = functions(&[OTHER, OTHER]);
    // The IDs of later versions are in no order.
    for (twin, id) in twins.iter_mut().zip(["z", "a"]) {
        twin.semantic_element_id = id.into();
    }
    save(&mut project, "first", twins.clone(), &["a.rs"]);
    note(&mut project, "upper", "z");
    note(&mut project, "lower", "a");
    for (twin, id) in twins.iter_mut().zip(["b.rs:f", "b.rs:f#2"]) {
        twin.semantic_element_id = id.into();
        twin.path = "b.rs".into();
    }
    let ids = save(&mut project, "renamed", twins, &["a.rs", "b.rs"]);
    assert_eq!(notes_on(&project, &ids[0]), ["upper".into()].into());
    assert_eq!(notes_on(&project, &ids[1]), ["lower".into()].into());
}

#[test]
fn two_functions_of_one_name_are_saved_although_the_clock_was_set_back() {
    for clock in [100_000, -100_000] {
        let (mut project, _) = moved_to("b.rs:f");
        save(&mut project, "new one", functions(&[OTHER]), &["a.rs"]);
        project.now += clock;
        // The ID of the new one still leads to the old one, which is now the second in this file.
        let both = functions(&[OTHER, FIRST]);
        let ids = save(&mut project, "moved back", both, &["a.rs", "b.rs"]);
        note(&mut project, "new", &ids[0]);
        note(&mut project, "old", &ids[1]);
        let both = functions(&[THIRD, FOURTH]);
        let ids = save(&mut project, "both rewritten", both, &["a.rs"]);
        assert_eq!(notes_on(&project, &ids[0]), ["new".into()].into());
        assert_eq!(notes_on(&project, &ids[1]), ["old".into()].into());
    }
}

#[test]
fn what_took_the_place_of_a_deleted_element_keeps_its_notes() {
    let resembles_first = "0000000000000001:ee";
    for (then, notes) in [
        (vec![at("a.rs:f", "rewritten", THIRD)], vec!["current"]),
        // The deleted one is back: its content tells so, or the other one moves back.
        (
            vec![at("a.rs:f", "edited", resembles_first)],
            vec!["former"],
        ),
        (
            vec![at("a.rs:f", "new", THIRD), at("b.rs:f", "new", FOURTH)],
            vec!["former", "current"],
        ),
    ] {
        let mut project = ProjectFixture::new();
        let former = vec![at("a.rs:f", "f", FIRST)];
        save(&mut project, "first", former, &["a.rs"]);
        note(&mut project, "former", "a.rs:f");
        save(&mut project, "deleted", vec![], &["a.rs"]);
        let current = vec![at("b.rs:f", "f", OTHER)];
        save(&mut project, "other", current, &["b.rs"]);
        note(&mut project, "current", "b.rs:f");
        let both = ["a.rs", "b.rs"];
        let moved = vec![at("a.rs:f", "f", OTHER)];
        save(&mut project, "moved", moved, &both);
        let ids = save(&mut project, "then", then, &both);
        let found = ids.iter().map(|id| notes_on(&project, id));
        let found = found.map(|notes| Vec::from_iter(notes).join(" "));
        assert_eq!(found.collect::<Vec<_>>(), notes);
    }
}

#[test]
fn a_project_that_already_holds_two_successors_of_one_file_is_saved_again() {
    let (mut project, moved) = moved_to("b.rs:f");
    let new = save(
        &mut project,
        "new",
        vec![at("a.rs:f", "new", OTHER)],
        &["a.rs"],
    );
    // Earlier releases continued the moved file in the new one as well.
    project.state.revision_links.push(SemanticRevisionLink {
        project_root: ROOT.into(),
        source_context: "git:main".into(),
        older: SemanticRecordRef::element(&moved),
        newer: SemanticRecordRef::element(&new[0]),
        created_at_ms: 1,
        commit_version: 1,
    });
    let b = save(
        &mut project,
        "b",
        vec![at("b.rs:f", "f2", FIRST)],
        &["b.rs"],
    );
    for files in [&["a.rs"][..], &["a.rs", "b.rs"], &[]] {
        let mut project = ProjectFixture {
            state: project.state.clone(),
            now: project.now,
        };
        let mut elements = vec![at("a.rs:f", "rewritten", THIRD)];
        if files != ["a.rs"] {
            elements.push(at("b.rs:f", "f2", FIRST));
        }
        let ids = save(&mut project, "again", elements, files);
        assert_eq!(earlier(&project, &ids[0]), new, "{files:?}");
        assert!(ids.get(1).is_none_or(|id| *id == b[0]), "{files:?}");
    }
}

#[test]
fn an_id_follows_its_element_to_another_place() {
    // Agents may name an element independently of its place. This one replaces another and leaves a wrapper behind.
    let mut project = ProjectFixture::new();
    let x = |path, body| SemanticElement {
        name: "f".into(),
        ..element("x", path, body)
    };
    let first = vec![x("a.rs", "X1"), at("b.rs:f", "replaced", THIRD)];
    save(&mut project, "first", first, &[]);
    let edited = save(&mut project, "edit", vec![x("a.rs", "X2")], &["a.rs"]);
    let after = vec![at("a.rs:f", "wrapper", OTHER), x("b.rs", "X3")];
    let ids = save(&mut project, "other file", after, &[]);
    assert!(earlier(&project, &ids[0]).is_empty());
    assert_eq!(earlier(&project, &ids[1]), edited);

    // It replaces a copy of itself, and returns rewritten after something else took its place.
    let mut project = ProjectFixture::new();
    let x = |path, print| SemanticElement {
        semantic_element_id: "x".into(),
        ..at(&format!("{path}:f"), print, print)
    };
    let first = vec![x("a.rs", FIRST), at("b.rs:f", "copy", FIRST)];
    save(&mut project, "first", first, &[]);
    note(&mut project, "x", "x");
    let ids = save(&mut project, "one of them", vec![x("b.rs", FIRST)], &[]);
    assert_eq!(notes_on(&project, &ids[0]), ["x".into()].into());
    save(&mut project, "gone", vec![], &[]);
    let other = vec![at("b.rs:f", "other", OTHER)];
    save(&mut project, "other", other, &[]);
    let ids = save(&mut project, "return", vec![x("b.rs", THIRD)], &[]);
    assert_eq!(notes_on(&project, &ids[0]), ["x".into()].into());

    // Another one with the same text beside it does not take its place.
    let mut project = ProjectFixture::new();
    save(&mut project, "first", vec![x("a.rs", FIRST)], &[]);
    save(&mut project, "other file", vec![x("b.rs", FIRST)], &[]);
    let both = || {
        let mut copy = at("b.rs:f", "copy", FIRST);
        copy.start_line = Some(9);
        vec![x("b.rs", FIRST), copy]
    };
    let ids = save(&mut project, "copy", both(), &[]);
    let again = save(&mut project, "again", both(), &[]);
    assert_eq!(again, ids, "nothing changed");

    // An element that returns rewritten, while the other file stays.
    let (mut project, moved) = moved_to("b.rs:f");
    let after = vec![
        at("a.rs:f", "rewritten", OTHER),
        at("b.rs:rest", "rest", THIRD),
    ];
    let ids = save(&mut project, "return", after, &["a.rs", "b.rs"]);
    assert_eq!(earlier(&project, &ids[0]), [moved]);
}

#[test]
fn one_id_used_in_several_files_is_saved_for_each_of_them() {
    // Agents' batches name an external package by itself and file it under every file that uses it.
    let mut project = ProjectFixture::new();
    let package = |file| vec![element("external:serde", file, "serde")];
    let ids = ["a.rs", "b.rs", "c.rs"]
        .map(|file| save(&mut project, file, package(file), &[file]).remove(0));
    let again = save(&mut project, "b again", package("b.rs"), &["b.rs"]);
    assert_eq!(again, [ids[1].clone()], "nothing changed");
    save(&mut project, "a without it", vec![], &["a.rs"]);
    save(&mut project, "d", package("d.rs"), &["d.rs"]);
    assert_eq!(project.selected().elements.len(), 3);
}
