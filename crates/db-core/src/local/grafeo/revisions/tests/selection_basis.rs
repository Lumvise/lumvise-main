//! Pins and citation claims load only what they read, and still end like a full-history plan.
use super::*;

const ROOT: &str = "/revisions";
const FOREIGN: &str = "/foreign";

enum Step {
    Select(SemanticRevisionSelectionUpdate),
    Acquire(SemanticCitationRetentionAcquire),
    Release(SemanticCitationRetentionRelease),
}

impl Step {
    /// What the shared policy decides when it sees the complete history.
    fn plan(
        &self,
        state: &SemanticRevisionState,
        now_ms: i64,
    ) -> Result<SemanticRevisionPublicationPlan> {
        let now = SemanticRevisionTimestamp {
            unix_ms: now_ms,
            rfc3339: "unused".into(),
        };
        let commit = state.commit_version + 1;
        Ok(match self {
            Self::Select(update) => state.plan_selection(update, &now, commit),
            Self::Acquire(claim) => state.plan_citation_acquisition(claim, "local", &now, commit),
            Self::Release(claim) => state.plan_citation_release(claim, "local", &now, commit),
        }?)
    }

    fn run(&self, storage: &SemanticStorage<'_>) -> Result<SemanticRevisionPublicationOutcome> {
        match self {
            Self::Select(update) => storage.select_revisions(update),
            Self::Acquire(claim) => storage.acquire_citation_retention(claim),
            Self::Release(claim) => storage.release_citation_retention(claim),
        }
    }
}

struct Project {
    db: DbCore,
    clock: Arc<RevisionTestClock>,
    project_id: String,
}

impl Project {
    fn new() -> Self {
        let clock = Arc::new(RevisionTestClock(AtomicI64::new(1000)));
        let db = DbCore::in_memory_with_clock(clock.clone()).unwrap();
        let project_id =
            crate::local::sql::project_lineages::ProjectLineageRepository::new(&db.conn)
                .get_or_create(ROOT)
                .unwrap()
                .project_id;
        Self {
            db,
            clock,
            project_id,
        }
    }

    fn storage(&self) -> SemanticStorage<'_> {
        self.db.storage_manager().semantic_storage()
    }

    fn history(&self) -> SemanticRevisionState {
        let mut state = self.storage().revision_history(ROOT).unwrap();
        state.normalize_order();
        state
    }

    fn publish(&self, request: &SemanticRevisionPublication) -> SemanticRevisionPublicationReceipt {
        self.clock.0.fetch_add(1000, Ordering::SeqCst);
        match self.storage().publish_revisions(request).unwrap() {
            SemanticRevisionPublicationOutcome::Accepted(receipt) => receipt,
            conflict => panic!("expected an accepted publication, got {conflict:?}"),
        }
    }

    /// The version of every artifact, as a caller that just read them would send it.
    fn artifact_edits(&self) -> std::collections::BTreeMap<String, u64> {
        let records = self.history().records.into_iter();
        records
            .filter_map(|row| Some((row.record.record_id, row.artifact_state?.edit_version)))
            .collect()
    }

    fn claim(&self, document: &str, records: &[SemanticRecordRef]) -> Step {
        Step::Acquire(SemanticCitationRetentionAcquire {
            project_root: ROOT.into(),
            project_id: self.project_id.clone(),
            source_context: "main".into(),
            intent: intent(document),
            records: records.to_vec(),
            artifact_edits: self.artifact_edits(),
        })
    }

    fn release(&self, document: &str) -> Step {
        Step::Release(SemanticCitationRetentionRelease {
            project_root: ROOT.into(),
            project_id: self.project_id.clone(),
            intent: intent(document),
            expected_generation: 1,
        })
    }

    fn select(
        &self,
        operation_id: &str,
        selection_id: &str,
        records: &[SemanticRecordRef],
        connection_ids: &[String],
    ) -> SemanticRevisionSelectionUpdate {
        let working = selection_id == "working";
        SemanticRevisionSelectionUpdate {
            operation_id: operation_id.into(),
            project_root: ROOT.into(),
            project_id: self.project_id.clone(),
            selection_id: selection_id.into(),
            source_context: "main".into(),
            expected_generation: self
                .history()
                .selection(selection_id)
                .map_or(0, |head| head.selection.generation),
            artifact_edits: self.artifact_edits(),
            mode: if working {
                SemanticSelectionMode::FollowAccepted
            } else {
                SemanticSelectionMode::Pinned
            },
            records: records.to_vec(),
            connection_ids: connection_ids.to_vec(),
            source_anchor: None,
        }
    }

    fn contents(&self) -> Vec<String> {
        let sql = self.db.conn.read_conn();
        let mut rows = sql
            .prepare("SELECT content_ref FROM artifact_blobs ORDER BY content_ref")
            .unwrap();
        let rows = rows.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    }

    fn last_changed(&self, element_id: &str) -> i64 {
        self.db.graph.read_open(|graph| {
            let nodes = super::super::super::graph_rows::nodes_by_label_and_property(
                graph,
                "SemanticElement",
                "semantic_element_id",
                element_id,
            );
            nodes.unwrap()[0]
                .get_property("last_changed_revision")
                .and_then(grafeo::Value::as_int64)
                .unwrap()
        })
    }

    /// Runs `step` and compares everything stored afterwards with the full-history plan.
    fn check(&self, name: &str, step: &Step) -> Result<SemanticRevisionPublicationOutcome> {
        let now_ms = self.clock.0.fetch_add(1000, Ordering::SeqCst) + 1000;
        let (before, contents) = (self.history(), self.contents());
        let mut expected = before.clone();
        let planned = step.plan(&before, now_ms);
        let actual = step.run(&self.storage());
        match (planned, &actual) {
            (Ok(plan), Ok(outcome)) => {
                assert_eq!(
                    &expected.apply_publication(plan).unwrap(),
                    outcome,
                    "{name}"
                );
            }
            (Err(planned), Err(error)) => {
                assert_eq!(planned.to_string(), error.to_string(), "{name}");
            }
            (planned, actual) => panic!("{name}: planned {planned:?}, got {actual:?}"),
        }
        expected.normalize_order();
        assert_eq!(self.history(), expected, "{name}");
        assert_eq!(self.contents(), contents, "{name}");
        self.assert_current_graph(name, &expected);
        actual
    }

    fn assert_current_graph(&self, name: &str, state: &SemanticRevisionState) {
        let snapshot = state.snapshot("working", "unused").unwrap().unwrap();
        let ids = |elements: Vec<SemanticElement>| {
            let ids = elements.into_iter().map(|row| row.semantic_element_id);
            ids.collect::<std::collections::BTreeSet<_>>()
        };
        assert_eq!(
            ids(self.storage().elements_for_project(ROOT).unwrap()),
            ids(snapshot.elements),
            "{name}"
        );
        assert_eq!(
            self.db.graph.read_open(|graph| {
                super::super::super::graph_rows::semantic_relationships_for_project_edges(
                    graph, ROOT,
                )
                .unwrap()
                .len()
            }),
            snapshot.connections.len(),
            "{name}"
        );
    }
}

fn intent(document: &str) -> SemanticCitationRetentionIntent {
    SemanticCitationRetentionIntent {
        space_id: "assistant-space".into(),
        document_id: document.into(),
        publication_id: format!("save-{document}"),
    }
}

#[test]
fn a_citation_reads_the_same_bodies_however_long_the_history_is() {
    let reads = |retained: i64| {
        let project = Project::new();
        let storage = project.storage();
        let mut first = request(&storage, "first", 0, note("note", "cited"));
        first.structure.as_mut().unwrap().elements[0].metadata =
            json!({"provider_instance_id": "files", "revision": -1});
        project.publish(&first);
        let mut advance = request(&storage, "unused", 0, note("unused", "unused"));
        advance.artifacts.clear();
        for revision in 0..retained {
            advance.operation_id = format!("advance-{revision}");
            advance.structure.as_mut().unwrap().elements[0].metadata =
                json!({"provider_instance_id": "files", "revision": revision});
            advance.expected = project.publish(&advance).accepted_scope;
        }
        let cited = [
            SemanticRecordRef::element("source"),
            SemanticRecordRef::artifact("note"),
        ];
        [project.claim("report", &cited), project.release("report")].map(|step| {
            super::super::super::revision_rows::take_revision_body_reads();
            assert!(matches!(
                step.run(&storage).unwrap(),
                SemanticRevisionPublicationOutcome::Accepted(_)
            ));
            super::super::super::revision_rows::take_revision_body_reads()
        })
    };
    let (short, long) = (reads(5), reads(50));
    assert_eq!(short, long);
}

#[test]
fn pins_and_citations_store_exactly_what_a_full_history_plan_stores() {
    let project = Project::new();
    let storage = project.storage();
    let source = SemanticRecordRef::element("source");
    let callee = SemanticRecordRef::element("callee");
    let first_note = SemanticRecordRef::artifact("note");

    // Several revisions of a source element with an inherited, then edited note.
    let mut initial = request(&storage, "initial", 1, note("note", "first"));
    let structure = initial.structure.as_mut().unwrap();
    let mut other = element(1);
    other.semantic_element_id = "callee".into();
    other.path = "callee.rs".into();
    structure.elements.push(other);
    structure.relationships.push(SemanticRelationship {
        project_root: ROOT.into(),
        source_element_id: "source".into(),
        target_element_id: "callee".into(),
        relationship_kind: "calls".into(),
        label: "calls".into(),
        metadata: json!({}),
    });
    let first = project.publish(&initial);
    for revision in 2..6 {
        let mut advance = initial.clone();
        advance.operation_id = format!("advance-{revision}");
        advance.expected = storage
            .revision_selection(ROOT, "working")
            .unwrap()
            .unwrap()
            .expectation;
        advance.structure.as_mut().unwrap().elements[0] = element(revision);
        advance.artifacts.clear();
        if revision == 4 {
            advance.artifacts.push(note("note", "edited"));
        }
        project.publish(&advance);
    }
    // A note in another context whose owner is selected only in `working`; it stays editable.
    let mut draft = request(&storage, "draft", 1, note("draft-note", "draft"));
    draft.selection_id = "draft".into();
    draft.source_context = "draft".into();
    draft.expected = Default::default();
    draft.structure = None;
    draft.artifacts[0].artifact.semantic_element_id = "callee".into();
    project.publish(&draft);
    let mut foreign = request(&storage, "foreign", 1, note("foreign-note", "foreign"));
    foreign.project_root = FOREIGN.into();
    foreign.project_id =
        crate::local::sql::project_lineages::ProjectLineageRepository::new(storage.conn)
            .get_or_create(FOREIGN)
            .unwrap()
            .project_id;
    foreign.expected = Default::default();
    let outsider = &mut foreign.structure.as_mut().unwrap().elements[0];
    outsider.project_root = FOREIGN.into();
    outsider.semantic_element_id = "outsider".into();
    foreign.artifacts[0].artifact.semantic_element_id = "outsider".into();
    project.publish(&foreign);
    let outsider = SemanticRecordRef::element("outsider");

    let accepted = |name: &str, step: Step| match project.check(name, &step).unwrap() {
        SemanticRevisionPublicationOutcome::Accepted(receipt) => receipt,
        conflict => panic!("{name}: {conflict:?}"),
    };
    let conflict = |name: &str, step: Step| {
        assert!(
            matches!(
                project.check(name, &step).unwrap(),
                SemanticRevisionPublicationOutcome::Conflict(_)
            ),
            "{name}"
        );
    };
    let rejected = |name: &str, step: Step| {
        assert!(project.check(name, &step).is_err(), "{name}");
    };

    let edge = first.accepted_scope.connection_ids.clone();
    let old = [source.clone(), first_note.clone(), callee.clone()];
    accepted(
        "pin with a connection",
        Step::Select(project.select("pin", "release-1", &old, &edge)),
    );
    let policy = SemanticRevisionRetentionPolicy::RevisionCount { revisions: 1 };
    let plan = storage
        .plan_revision_retention(ROOT, "collect", &policy)
        .unwrap();
    let collected = storage.collect_revision_retention(&plan, &policy).unwrap();
    let pruned = collected.pruned_records[0].clone();

    let claim = project.claim("a", &old[..2]);
    accepted("claim", project.claim("a", &old[..2]));
    accepted("claim replay", claim);
    accepted(
        "overlapping claim",
        project.claim("b", &[source.clone(), callee.clone()]),
    );
    accepted("release", project.release("a"));
    accepted("release replay", project.release("a"));
    rejected("claim after release", project.claim("a", &old[..2]));
    rejected("unknown release", project.release("never"));
    rejected("pruned evidence", project.claim("c", &[pruned]));
    rejected("foreign evidence", project.claim("c", &[outsider.clone()]));
    let mut other_lineage = project.select("lineage", "release-1", &[outsider], &[]);
    other_lineage.project_id = "another-lineage".into();
    conflict("other lineage", Step::Select(other_lineage));
    let mut stale = project.select("stale", "release-1", &[], &[]);
    stale.expected_generation = 0;
    conflict("stale generation", Step::Select(stale));
    rejected(
        "collection id reuse",
        Step::Select(project.select("collect", "release-2", &old, &[])),
    );
    accepted(
        "connection without its endpoints",
        Step::Select(project.select("edge", "edge", &[], &edge)),
    );
    let mut second = project.select("second", "second", &[], &[]);
    second.mode = SemanticSelectionMode::FollowAccepted;
    rejected("second follower", Step::Select(second));

    // `working` drops the note, and its owner has to announce that.
    let working = project.history().selection("working").unwrap().clone();
    let elements = working.records.iter();
    let elements = elements
        .filter(|record| record.kind == SemanticRecordKind::Element)
        .cloned()
        .collect::<Vec<_>>();
    let owner = elements.iter().find(|record| **record != callee).unwrap();
    let removed = accepted(
        "working without its note",
        Step::Select(project.select("drop", "working", &elements, &working.connection_ids)),
    );
    assert_eq!(
        project.last_changed(&owner.record_id),
        removed.commit_version
    );
    accepted(
        "working without the callee",
        Step::Select(project.select("shrink", "working", &[owner.clone()], &[])),
    );
    accepted("second release", project.release("b"));
    // Only the pin still holds the callee: emptying it retires the callee, which freezes the
    // note another context attached to it.
    let draft_note = SemanticRecordRef::artifact("draft-note");
    let frozen = || {
        let history = project.history();
        let row = history.records.iter().find(|row| row.record == draft_note);
        row.unwrap().artifact_state.as_ref().unwrap().frozen
    };
    assert!(!frozen());
    accepted(
        "empty pin",
        Step::Select(project.select("unpin", "release-1", &[], &[])),
    );
    assert!(frozen());
}
