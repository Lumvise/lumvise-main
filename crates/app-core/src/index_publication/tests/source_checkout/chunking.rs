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
        let before = upgrade.checkout.before_scan(&control()).unwrap();
        let frozen = upgrade
            .checkout
            .freeze_batch_with_failures(upgrade.upgraded.clone(), true, before, &[], &control())
            .unwrap();
        let Some((frozen, left_over)) = frozen else {
            assert!(round >= 2, "upgrade must require several acceptances");
            assert_eq!(
                upgrade.journal().inventory(&control()).unwrap(),
                expected_inventory
            );
            assert_eq!(current_calls(&upgrade), calls(&[("a", "b"), ("c", "a")]));
            return;
        };
        assert!(frozen.batch.semantic_elements.len() <= EXPECTED_PUBLICATION_CAP);
        assert!(operations.insert(frozen.operation_id.clone()));
        assert_whole_paths(&frozen);
        upgrade.fixture.publish(&upgrade.checkout);
        assert_deferred_digests(&upgrade, &old_inventory, &frozen);
        assert_eq!(
            left_over,
            upgrade.journal().inventory(&control()).unwrap() != expected_inventory,
            "another pass is due exactly while accepted files lack the upgrade"
        );
    }
    panic!("projection upgrade did not converge after eight accepted publications");
}

/// Saves these files, each with this many elements, and returns the calls after every save and whether more is due.
fn pull(files: &[(&str, &str, usize)]) -> Vec<(BTreeSet<(String, String)>, bool)> {
    let upgrade = ProjectionUpgrade::new();
    upgrade.accept_base();
    let root = upgrade.fixture.root.path();
    for (path, source, _) in files {
        fs::write(root.join(path), source).unwrap();
    }
    let mut pulled = upgrade.fixture.projected_batch(&upgrade.checkout, root);
    for path in ["a.rs", "b.rs", "c.rs"] {
        if files.iter().all(|(file, _, _)| *file != path) {
            pad_projected_path(&mut pulled, path, ELEMENTS_PER_PATH);
        }
    }
    for (path, _, count) in files {
        pad_projected_path(&mut pulled, path, *count);
    }
    let mut saves = Vec::new();
    for _ in 0..4 {
        let before = upgrade.checkout.before_scan(&control()).unwrap();
        let frozen = upgrade
            .checkout
            .freeze_batch_with_failures(pulled.clone(), true, before, &[], &control())
            .unwrap();
        let Some((_, left_over)) = frozen else {
            break;
        };
        upgrade.fixture.publish(&upgrade.checkout);
        saves.push((current_calls(&upgrade), left_over));
    }
    saves
}

#[test]
fn a_call_of_something_new_in_a_later_chunk_follows_once_that_is_stored() {
    let saves = pull(&[
        (
            "c.rs",
            "fn c() { a(); }\nfn known_file() {}\n",
            ELEMENTS_PER_PATH,
        ),
        (
            "d.rs",
            "fn d() { same_chunk(); known_file(); new_file(); }\n",
            ELEMENTS_PER_PATH,
        ),
        ("e.rs", "fn same_chunk() {}\n", ELEMENTS_PER_PATH),
        ("f.rs", "fn new_file() {}\n", ELEMENTS_PER_PATH),
    ]);
    let known = [("a", "b"), ("c", "a"), ("d", "same_chunk")];
    let later = [("d", "known_file"), ("d", "new_file")];
    let expected = [
        (calls(&known), true), // d.rs and e.rs
        (calls(&known), true), // f.rs and c.rs; no room for d.rs, which calls them
        (calls(&[&known[..], &later].concat()), false),
    ];
    assert_eq!(saves, expected);
}

#[test]
fn a_file_over_the_limit_lets_what_it_calls_go_first() {
    let saves = pull(&[
        ("b.rs", "fn b() { new(); }\n", EXPECTED_PUBLICATION_CAP + 1),
        ("c.rs", "fn c() { a(); }\nfn new() {}\n", ELEMENTS_PER_PATH),
    ]);
    let expected = [
        (calls(&[("a", "gone"), ("c", "a")]), true), // b.rs alone; a.rs calls its former version
        (calls(&[("a", "b"), ("c", "a")]), true),
        (calls(&[("a", "b"), ("b", "new"), ("c", "a")]), false),
    ];
    assert_eq!(saves, expected);
}

/// Saves the project while `busy` changes before every save, until nothing is left over.
/// Files have this many elements each. Returns the files of every save and whether it ended.
fn save_while_changing(
    fixture: &SourceCheckoutFixture,
    checkout: &IndexSourceCheckout,
    (busy, source): (&str, &str),
    sizes: &[(&str, usize)],
) -> (Vec<BTreeSet<String>>, bool) {
    let root = fixture.root.path();
    let mut saves = Vec::new();
    for round in 1..=4 {
        fs::write(root.join(busy), format!("{source} // {round}\n")).unwrap();
        let mut batch = fixture.projected_batch(checkout, root);
        for (path, count) in sizes {
            pad_projected_path(&mut batch, path, *count);
        }
        let before = checkout.before_scan(&control()).unwrap();
        let (frozen, left_over) = checkout
            .freeze_batch_with_failures(batch, true, before, &[], &control())
            .unwrap()
            .unwrap();
        fixture.publish(checkout);
        let files = frozen.inventory.into_iter().map(|entry| entry.path);
        saves.push(files.collect());
        if !left_over {
            return (saves, true);
        }
    }
    (saves, false)
}

#[test]
fn a_file_that_keeps_changing_does_not_hold_back_what_waits_for_room() {
    const OVER: usize = EXPECTED_PUBLICATION_CAP + 1;
    for busy in [1, OVER] {
        let fixture = SourceCheckoutFixture::new();
        let root = fixture.root.path();
        let checkout = fixture.checkout(root, "busy");
        fixture.prepare(&checkout, root).unwrap();
        fixture.publish(&checkout);
        fs::write(root.join("b.rs"), "fn b() { waiting(); }\n").unwrap();
        let sizes = [("a.rs", busy), ("b.rs", OVER)];
        let (saves, ended) =
            save_while_changing(&fixture, &checkout, ("a.rs", "fn a() {}"), &sizes);
        assert!(ended, "{saves:?}");
        assert!(saves[1].contains("b.rs"), "{saves:?}");
    }
}

#[test]
fn callers_take_turns_while_what_they_call_keeps_changing() {
    let fixture = SourceCheckoutFixture::new();
    let root = fixture.root.path();
    let callers = ["c.rs", "d.rs"].map(|file| (file, EXPECTED_PUBLICATION_CAP / 2 + 1));
    for (file, _) in callers {
        fs::write(root.join(file), "fn caller() { b(); }\n").unwrap();
    }
    let checkout = fixture.checkout(root, "busy");
    fixture.prepare(&checkout, root).unwrap();
    fixture.publish(&checkout);
    let (saves, _) = save_while_changing(&fixture, &checkout, ("b.rs", "fn b() {}"), &callers);
    for (file, _) in callers {
        let turns = saves
            .windows(2)
            .all(|two| two.iter().any(|save| save.contains(file)));
        assert!(turns, "{file} waited for more than one save: {saves:?}");
    }
}

#[test]
fn a_renamed_file_keeps_its_history_when_a_pull_is_split() {
    let upgrade = ProjectionUpgrade::new();
    let root = upgrade.fixture.root.path();
    fs::write(root.join("early.rs"), "fn moved() { let same = 1; }\n").unwrap();
    let mut original = upgrade.original.clone();
    let early = upgrade.fixture.projected_batch(&upgrade.checkout, root);
    let id = |batch: &IndexBatchRequest| {
        let mut elements = batch.semantic_elements.iter();
        let moved = elements.find(|element| element.semantic_element_name == "moved");
        SemanticRecordRef::element(&moved.unwrap().semantic_element_id)
    };
    let before_rename = id(&early);
    original.semantic_elements.extend(
        early
            .semantic_elements
            .into_iter()
            .filter(|element| element.path == "early.rs"),
    );
    upgrade.freeze(original).unwrap();
    upgrade.fixture.publish(&upgrade.checkout);

    fs::rename(root.join("early.rs"), root.join("later.rs")).unwrap();
    for file in ["a.rs", "b.rs", "c.rs"] {
        fs::write(
            root.join(file),
            format!("fn {}() {{}} // pulled\n", &file[..1]),
        )
        .unwrap();
    }
    let mut pulled = upgrade.fixture.projected_batch(&upgrade.checkout, root);
    for path in ["a.rs", "b.rs", "c.rs", "later.rs"] {
        pad_projected_path(&mut pulled, path, ELEMENTS_PER_PATH);
    }
    let mut links = Vec::new();
    for _ in 0..2 {
        upgrade.freeze(pulled.clone()).unwrap();
        links.extend(upgrade.fixture.publish(&upgrade.checkout).revision_links);
    }
    assert!(upgrade.freeze(pulled.clone()).is_none(), "two saves");
    let renamed = links.iter().find(|link| link.newer == id(&pulled));
    assert_eq!(renamed.map(|link| &link.older), Some(&before_rename));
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

/// Caller and called function of every selected call; "gone" stands for an unselected end.
fn current_calls(upgrade: &ProjectionUpgrade) -> BTreeSet<(String, String)> {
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
    let name = |id: &str| {
        let selected = snapshot
            .elements
            .iter()
            .find(|element| element.semantic_element_id == id);
        selected.map_or("gone".into(), |element| element.name.clone())
    };
    snapshot
        .connections
        .iter()
        .map(|edge| &edge.relationship)
        .filter(|edge| edge.label == "calls")
        .map(|edge| (name(&edge.source_element_id), name(&edge.target_element_id)))
        .collect()
}

fn calls(expected: &[(&str, &str)]) -> BTreeSet<(String, String)> {
    let owned = |(from, to): &(&str, &str)| ((*from).to_owned(), (*to).to_owned());
    expected.iter().map(owned).collect()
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
    assert_eq!(current_calls(&upgrade), calls(&[("a", "b"), ("c", "a")]));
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
