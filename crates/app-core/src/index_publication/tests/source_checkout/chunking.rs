//! Checkout-level projection upgrades must converge through bounded, independently accepted writes.
use super::*;

const ELEMENTS_PER_PATH: usize = 5_100;
const EXPECTED_PUBLICATION_CAP: usize = 15_000;

struct ProjectionUpgrade {
    fixture: SourceCheckoutFixture,
    checkout: IndexSourceCheckout,
    original: IndexBatchRequest,
    upgraded: IndexBatchRequest,
}

impl ProjectionUpgrade {
    fn new() -> Self {
        let fixture = SourceCheckoutFixture::new();
        fs::write(fixture.root.path().join("c.rs"), "fn c() { a(); }\n").unwrap();
        let checkout = fixture.checkout(fixture.root.path(), "chunk-upgrade");
        let mut original = fixture.projected_batch(&checkout, fixture.root.path());
        for path in ["a.rs", "b.rs", "c.rs"] {
            pad_projected_path(&mut original, path, ELEMENTS_PER_PATH);
        }
        let mut upgraded = original.clone();
        for element in &mut upgraded.semantic_elements {
            element.metadata.as_mut().unwrap()["projection_version"] = json!(2);
        }
        Self {
            fixture,
            checkout,
            original,
            upgraded,
        }
    }

    fn freeze(&self, batch: IndexBatchRequest) -> Option<FrozenIndexPublication> {
        let before = self.checkout.before_scan(&control()).unwrap();
        self.checkout
            .freeze_batch(batch, true, before, &control())
            .unwrap()
    }

    fn accept_base(&self) {
        let frozen = self.freeze(self.original.clone()).unwrap();
        assert!(frozen.batch.semantic_elements.len() > EXPECTED_PUBLICATION_CAP);
        assert!(frozen.batch.replace_paths.is_empty());
        assert_eq!(self.checkout.pending(&control()).unwrap(), Some(frozen));
        self.fixture.publish(&self.checkout);
    }

    fn journal(&self) -> IndexPublicationJournal {
        let binding = super::super::super::source_binding::resolve(
            self.fixture.store.local.as_ref(),
            self.fixture.store.local.clone(),
            "chunk-upgrade",
            self.fixture.root.path(),
            ROOT,
            PROVIDER,
            &control(),
        )
        .unwrap();
        IndexPublicationJournal::new(
            self.fixture.store.local.clone(),
            self.fixture.store.local.clone(),
            binding,
            ROOT.into(),
        )
        .unwrap()
    }

    fn legacy_pending(&self) -> FrozenIndexPublication {
        let journal = self.journal();
        let mut batch = self.upgraded.clone();
        // Like the live repo2 replay: one path filter per changed file, frozen before chunking.
        batch.replace_paths = vec!["a.rs".into(), "b.rs".into(), "c.rs".into()];
        let mut partition = source_partition_for_test();
        partition.replace_paths = batch.replace_paths.clone();
        batch.revision_observation = Some(journal.observation(&partition, &control()).unwrap());
        let frozen = FrozenIndexPublication {
            operation_id: "legacy-oversized-projection".into(),
            inventory: source_projection::projected_inventory(&batch).unwrap(),
            batch,
        };
        journal.freeze(&frozen, &control()).unwrap();
        frozen
    }
}

fn source_partition_for_test() -> SemanticPartition {
    SemanticPartition {
        project_root: ROOT.into(),
        provider_instance_id: Some(PROVIDER.into()),
        replace_paths: vec![],
    }
}

fn pad_projected_path(batch: &mut IndexBatchRequest, path: &str, count: usize) {
    let root = batch
        .semantic_elements
        .iter()
        .find(|element| element.path == path)
        .unwrap()
        .clone();
    let existing = batch
        .semantic_elements
        .iter()
        .filter(|element| element.path == path)
        .count();
    for index in existing..count {
        let mut declaration = root.clone();
        declaration.semantic_element_id = format!("{}padding-{index}", root.semantic_element_id);
        declaration.semantic_element_name = format!("padding_{index}");
        declaration.semantic_element_type = "function".into();
        declaration.parent_element_id = Some(root.semantic_element_id.clone());
        declaration.content_fingerprint = None;
        declaration.metadata = Some(json!({"kind":"function"}));
        batch.semantic_elements.push(declaration);
    }
}

#[test]
fn projection_upgrade_chunks_converge_with_all_paths_and_current_call_edges() {
    let upgrade = ProjectionUpgrade::new();
    upgrade.accept_base();
    let old_inventory = upgrade.journal().inventory(&control()).unwrap();
    let expected_inventory = source_projection::projected_inventory(&upgrade.upgraded).unwrap();
    for (old, new) in old_inventory.iter().zip(&expected_inventory) {
        assert_eq!(old.source_sha256, new.source_sha256);
        assert_ne!(old.projection_sha256, new.projection_sha256);
    }
    let mut operations = BTreeSet::new();
    for round in 0..8 {
        let Some(frozen) = upgrade.freeze(upgrade.upgraded.clone()) else {
            assert!(round >= 2, "upgrade must require several acceptances");
            assert_eq!(
                upgrade.journal().inventory(&control()).unwrap(),
                expected_inventory
            );
            assert_current_call_edges(&upgrade);
            return;
        };
        assert!(frozen.batch.semantic_elements.len() <= EXPECTED_PUBLICATION_CAP);
        assert!(operations.insert(frozen.operation_id.clone()));
        assert_whole_paths(&frozen);
        upgrade.fixture.publish(&upgrade.checkout);
        assert_deferred_digests(&upgrade, &old_inventory, &frozen);
    }
    panic!("projection upgrade did not converge after eight accepted publications");
}

fn assert_whole_paths(frozen: &FrozenIndexPublication) {
    for path in &frozen.inventory {
        assert_eq!(
            frozen
                .batch
                .semantic_elements
                .iter()
                .filter(|element| element.path == path.path)
                .count(),
            ELEMENTS_PER_PATH
        );
    }
}

fn assert_deferred_digests(
    upgrade: &ProjectionUpgrade,
    old: &[IndexPathDigest],
    frozen: &FrozenIndexPublication,
) {
    let inventory = upgrade.journal().inventory(&control()).unwrap();
    for previous in old {
        let current = inventory
            .iter()
            .find(|entry| entry.path == previous.path)
            .unwrap();
        if frozen
            .observation()
            .unwrap()
            .producer_base
            .as_ref()
            .unwrap()
            .expected_generation
            == 1
            && !frozen
                .inventory
                .iter()
                .any(|entry| entry.path == previous.path)
        {
            assert_eq!(current, previous);
        }
    }
}

fn assert_current_call_edges(upgrade: &ProjectionUpgrade) {
    let result = SemanticPersistence::execute(
        upgrade.fixture.store.local.as_ref(),
        SemanticOperation::RevisionSelection {
            project_root: ROOT.into(),
            selection_id: "working".into(),
        },
        &control(),
    )
    .unwrap();
    let SemanticResult::RevisionSelection(Some(snapshot)) = result else {
        panic!("expected working selection")
    };
    let selected = snapshot
        .elements
        .iter()
        .map(|element| element.semantic_element_id.as_str())
        .collect::<BTreeSet<_>>();
    let calls = snapshot
        .connections
        .iter()
        .filter(|edge| edge.relationship.label == "calls")
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2, "a calls b and c calls a must both survive");
    for edge in calls {
        assert!(selected.contains(edge.relationship.source_element_id.as_str()));
        assert!(selected.contains(edge.relationship.target_element_id.as_str()));
    }
}

fn empty_selection(upgrade: &ProjectionUpgrade, selection_id: &str) {
    let execute = |operation| {
        SemanticPersistence::execute(upgrade.fixture.store.local.as_ref(), operation, &control())
            .unwrap()
    };
    let SemanticResult::RevisionSelection(Some(current)) =
        execute(SemanticOperation::RevisionSelection {
            project_root: ROOT.into(),
            selection_id: selection_id.into(),
        })
    else {
        panic!("expected selection {selection_id}")
    };
    let result = execute(SemanticOperation::SelectRevisions(
        lumvise_db_core::SemanticRevisionSelectionUpdate {
            operation_id: format!("empty-{selection_id}"),
            project_root: ROOT.into(),
            project_id: upgrade.journal().binding.project_id.clone(),
            selection_id: selection_id.into(),
            source_context: current.selection.source_context,
            expected_generation: current.selection.generation,
            artifact_edits: Default::default(),
            mode: current.selection.mode,
            records: vec![],
            connection_ids: vec![],
            source_anchor: None,
        },
    ));
    let SemanticResult::RevisionPublication(outcome) = result else {
        panic!("expected selection outcome")
    };
    accepted(outcome);
}

#[test]
fn a_removed_large_project_returns_in_one_publication() {
    let upgrade = ProjectionUpgrade::new();
    upgrade.accept_base();
    let pin = upgrade.journal().rows.producer_selection_id();
    empty_selection(&upgrade, &pin);
    empty_selection(&upgrade, "working");
    forget_checkout(upgrade.fixture.store.local.clone(), &pin).unwrap();
    // Chunks would call elements that no chunk has published yet.
    upgrade.accept_base();
    assert_current_call_edges(&upgrade);
}

#[test]
fn oversized_unaccepted_pending_is_superseded_and_rescanned() {
    let upgrade = ProjectionUpgrade::new();
    upgrade.accept_base();
    let pending = upgrade.legacy_pending();
    let before = upgrade.journal().inventory(&control()).unwrap();
    assert!(upgrade.checkout.pending(&control()).unwrap().is_none());
    assert_eq!(upgrade.journal().inventory(&control()).unwrap(), before);
    let rescanned = upgrade.freeze(upgrade.upgraded.clone()).unwrap();
    assert_ne!(rescanned.operation_id, pending.operation_id);
    assert!(rescanned.batch.semantic_elements.len() <= EXPECTED_PUBLICATION_CAP);
    assert!(upgrade.journal().freeze(&pending, &control()).is_err());
}

#[test]
fn oversized_accepted_pending_keeps_its_exact_replay() {
    let upgrade = ProjectionUpgrade::new();
    upgrade.accept_base();
    let pending = upgrade.legacy_pending();
    let result = SemanticPersistence::execute(
        upgrade.fixture.store.local.as_ref(),
        SemanticOperation::PublishRevisions(normalized_request(&pending)),
        &control(),
    )
    .unwrap();
    let SemanticResult::RevisionPublication(outcome) = result else {
        panic!("expected accepted publication")
    };
    let receipt = accepted(outcome);
    assert_eq!(upgrade.checkout.pending(&control()).unwrap(), Some(pending));
    upgrade.checkout.acknowledge(&receipt, &control()).unwrap();
    assert!(upgrade.freeze(upgrade.upgraded.clone()).is_none());
}

#[test]
fn chunked_directory_projection_preserves_deferred_descendant_inventory() {
    let mut upgrade = ProjectionUpgrade::new();
    let mut directory = upgrade.original.semantic_elements[0].clone();
    directory.semantic_element_id = "projected-directory".into();
    directory.path = "src".into();
    directory.semantic_element_name = "src".into();
    directory.semantic_element_type = "directory".into();
    directory.parent_element_id = None;
    directory.metadata = Some(json!({"kind":"directory"}));
    for element in &mut upgrade.original.semantic_elements {
        element.path = format!("src/{}", element.path);
        if element.parent_element_id.is_none() {
            element.parent_element_id = Some(directory.semantic_element_id.clone());
        }
    }
    upgrade.original.semantic_elements.push(directory);
    upgrade.upgraded = upgrade.original.clone();
    for element in &mut upgrade.upgraded.semantic_elements {
        element.metadata.as_mut().unwrap()["projection_version"] = json!(2);
    }
    upgrade.accept_base();
    let frozen = upgrade.freeze(upgrade.upgraded.clone()).unwrap();
    // The `src` replace scope owns its subtree, so the directory chunk carries every descendant
    // even past the cap; splitting it would delete the deferred files.
    for path in ["src", "src/a.rs", "src/b.rs", "src/c.rs"] {
        assert!(
            frozen.inventory.iter().any(|entry| entry.path == path),
            "{path} must ride with its directory scope"
        );
    }
    let sent: BTreeSet<_> = frozen
        .batch
        .semantic_elements
        .iter()
        .map(|element| element.path.as_str())
        .collect();
    for path in ["src/a.rs", "src/b.rs", "src/c.rs"] {
        assert!(
            sent.contains(path),
            "{path}: every descendant's records are re-sent"
        );
    }
    upgrade.fixture.publish(&upgrade.checkout);
    assert!(
        upgrade
            .journal()
            .inventory(&control())
            .unwrap()
            .iter()
            .any(|entry| entry.path == "src/c.rs"),
        "no descendant of a published directory may be lost"
    );
}
