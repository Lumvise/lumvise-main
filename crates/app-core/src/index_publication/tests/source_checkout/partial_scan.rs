//! A scan of a few files must decide like a full one without reading every checkpoint row.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Counts the reads that return the checkpoint rows of every source file.
struct WholeCheckpointReads {
    local: Arc<LocalPersistence>,
    count: AtomicUsize,
}

impl RelationalPersistence for WholeCheckpointReads {
    fn execute(
        &self,
        operation: RelationalOperation,
        control: &InvocationControl,
    ) -> PersistenceResult<RelationalResult> {
        if matches!(&operation, RelationalOperation::PagePluginData { key_prefix: Some(prefix), .. } if prefix.ends_with("/path/"))
        {
            self.count.fetch_add(1, Ordering::AcqRel);
        }
        RelationalPersistence::execute(&*self.local, operation, control)
    }

    fn readiness(&self) -> PersistenceResult<RelationalReadiness> {
        RelationalPersistence::readiness(&*self.local)
    }
}

/// `a.rs` calls `b.rs`, whose accepted ID already differs from the one the parser produces.
fn checkout_with_replaced_target() -> (
    SourceCheckoutFixture,
    IndexSourceCheckout,
    Arc<WholeCheckpointReads>,
) {
    let fixture = SourceCheckoutFixture::new();
    let reads = Arc::new(WholeCheckpointReads {
        local: fixture.store.local.clone(),
        count: AtomicUsize::new(0),
    });
    let checkout = IndexSourceCheckout::open(
        fixture.store.local.clone(),
        reads.clone(),
        "A",
        fixture.root.path(),
        ROOT,
        PROVIDER,
        &control(),
    )
    .unwrap();
    fixture.prepare(&checkout, fixture.root.path()).unwrap();
    fixture.publish(&checkout);
    fs::write(
        fixture.root.path().join("b.rs"),
        "fn b() { let revision = 2; }\n",
    )
    .unwrap();
    fixture.prepare(&checkout, fixture.root.path()).unwrap();
    let receipt = fixture.publish(&checkout);
    assert!(
        receipt
            .remaps
            .iter()
            .any(|remap| remap.incoming != remap.accepted)
    );
    reads.count.store(0, Ordering::Release);
    (fixture, checkout, reads)
}

fn freeze_only(
    fixture: &SourceCheckoutFixture,
    checkout: &IndexSourceCheckout,
    path: &str,
) -> Option<FrozenIndexPublication> {
    let before = checkout.before_scan(&control()).unwrap();
    let mut batch = fixture.projected_batch(checkout, fixture.root.path());
    batch.semantic_elements.retain(|item| item.path == path);
    let sources: BTreeSet<_> = batch
        .semantic_elements
        .iter()
        .map(|item| item.semantic_element_id.clone())
        .collect();
    batch
        .semantic_relationships
        .retain(|edge| sources.contains(&edge.source_element_id));
    checkout
        .freeze_batch(batch, false, before, &control())
        .unwrap()
}

#[test]
fn an_unchanged_caller_is_not_republished_when_its_target_was_not_scanned() {
    let (fixture, checkout, _) = checkout_with_replaced_target();
    assert!(freeze_only(&fixture, &checkout, "a.rs").is_none());
}

#[test]
fn publishing_one_edited_file_never_reads_the_whole_checkpoint() {
    let (fixture, checkout, reads) = checkout_with_replaced_target();
    fs::write(
        fixture.root.path().join("a.rs"),
        "fn a() { b(); let edited = 1; }\n",
    )
    .unwrap();
    let frozen = freeze_only(&fixture, &checkout, "a.rs").unwrap();
    assert_eq!(frozen.batch.replace_paths, ["a.rs"]);
    fixture.publish(&checkout);
    assert_eq!(reads.count.load(Ordering::Acquire), 0);
}
