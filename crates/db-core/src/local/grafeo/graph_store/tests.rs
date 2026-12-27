use super::GraphStore;
use crate::local::grafeo::graph_reads::CommittedGraph;
use crate::{
    DbError, Result, SemanticGraphGranularity, SemanticGraphProjection,
    SemanticGraphProjectionRequest,
};
use grafeo::GrafeoDB;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

#[test]
fn search_cache_revision_ignores_artifact_and_vector_writes_but_tracks_element_edits() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let element = store
        .write(|graph| graph.create_semantic_node("element", []))
        .unwrap();
    let revision = store.element_revision.load(Ordering::Acquire);
    for label in ["SemanticArtifact", "SemanticElementNameVector"] {
        let node = store
            .write(|graph| graph.create_node_with_props(&[label], []))
            .unwrap();
        store
            .write(|graph| graph.set_node_property(node, "semantic_element_id", "element".into()))
            .unwrap();
        store.write(|graph| graph.delete_node(node)).unwrap();
    }
    assert_eq!(store.element_revision.load(Ordering::Acquire), revision);
    store
        .write(|graph| graph.set_node_property(element, "name", "renamed".into()))
        .unwrap();
    assert!(store.element_revision.load(Ordering::Acquire) > revision);
    let renamed = store.element_revision.load(Ordering::Acquire);
    store.write(|graph| graph.delete_node(element)).unwrap();
    assert!(store.element_revision.load(Ordering::Acquire) > renamed);
}

#[test]
fn automatic_checkpoint_allows_published_reads_with_a_waiting_writer() {
    let store = Arc::new(GraphStore::new(GrafeoDB::new_in_memory()));
    let (entered, checkpoint_started) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.work.checkpoint_probe.lock().unwrap() = Some(super::CheckpointProbe {
        entered,
        release: resume,
    });
    let publishing_store = Arc::clone(&store);
    let publisher = thread::spawn(move || {
        publishing_store.write_semantic_through_post_commit(
            |graph| {
                graph.create_node_with_props(&["Published"], [])?;
                Ok(())
            },
            |_| Ok(()),
            |_| super::SEMANTIC_ENTITIES_PER_CHECKPOINT,
        )
    });
    checkpoint_started
        .recv_timeout(Duration::from_secs(2))
        .unwrap();
    let writing_store = Arc::clone(&store);
    let (written, write_completed) = mpsc::channel();
    let writer = thread::spawn(move || {
        let result = writing_store.write(|graph| graph.create_node_with_props(&["Later"], []));
        written.send(()).unwrap();
        result
    });
    let writer_waited = write_completed
        .recv_timeout(Duration::from_millis(30))
        .is_err();
    let reading_store = Arc::clone(&store);
    let (read, read_completed) = mpsc::channel();
    let reader = thread::spawn(move || {
        read.send(reading_store.stable_read(|graph| Ok(graph.all_nodes().unwrap().len())))
            .unwrap();
    });
    let observed = read_completed.recv_timeout(Duration::from_secs(2));
    release.send(()).unwrap();
    publisher.join().unwrap().unwrap();
    writer.join().unwrap().unwrap();
    reader.join().unwrap();
    assert!(writer_waited, "checkpoint must retain writer exclusion");
    assert_eq!(
        observed.unwrap().unwrap(),
        1,
        "read must see the published graph during checkpoint"
    );
    assert_eq!(
        store
            .stable_read(|graph| Ok(graph.all_nodes().unwrap().len()))
            .unwrap(),
        2
    );
}

#[test]
fn failed_post_commit_invalidates_projection_cache_and_blocks_stable_reads() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let request = SemanticGraphProjectionRequest {
        project_root: "/repo".into(),
        target_path: None,
        granularity: SemanticGraphGranularity::File,
        recursive: true,
        include_external: false,
        include_first_neighbors: false,
    };
    store.cache_projection(
        0,
        request,
        SemanticGraphProjection {
            commit_version: 0,
            published_at: "initial".into(),
            project_root: "/repo".into(),
            nodes: Vec::new(),
            edges: Vec::new(),
        },
    );

    let result = store
        .write_semantic_through_post_commit(
            |graph| {
                graph.create_node_with_props(&["Mutated"], [])?;
                Ok(())
            },
            |_| Err::<(), _>(DbError::Grafeo("forced SQL publication failure".into())),
            |_| 1,
        )
        .unwrap();
    match result {
        super::GraphPostCommit::Failed(error) => {
            assert!(error.to_string().contains("forced SQL publication failure"));
        }
        super::GraphPostCommit::Completed(_) => panic!("publication unexpectedly succeeded"),
        super::GraphPostCommit::RolledBack(_) => panic!("publication had already committed"),
    }
    assert_eq!(store.projection_cache_len(), 0);
    assert!(store.checkpoint().is_err());
    assert_eq!(store.read_open(|graph| graph.all_nodes().unwrap().len()), 1);
    let read_error = store.stable_read(|_| Ok(())).unwrap_err();
    assert!(
        read_error
            .to_string()
            .contains("forced SQL publication failure")
    );

    let result = store
        .write_semantic_through_post_commit(
            |graph| {
                graph.create_node_with_props(&["Recovered"], [])?;
                Ok(())
            },
            |_| Ok(()),
            |_| 0,
        )
        .err()
        .expect("an unrelated publication must not clear the original failure");
    assert!(
        result
            .to_string()
            .contains("forced SQL publication failure")
    );
    assert!(store.stable_read(|_| Ok(())).is_err());
}

#[test]
fn failed_graph_transaction_rolls_back_all_changes() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let result = write_then_fail(&store);
    assert!(result.is_err());
    assert_eq!(store.read_open(|graph| graph.all_nodes().unwrap().len()), 0);
    assert!(rolled_back_property_index_is_empty(&store));
}

#[test]
fn leased_snapshot_does_not_observe_uncommitted_graph_changes() {
    let store = Arc::new(GraphStore::new(GrafeoDB::new_in_memory()));
    let snapshot = store.snapshot().unwrap();
    let (changed_rx, release_tx, writer) = spawn_pending_writer(Arc::clone(&store));
    changed_rx.recv().unwrap();
    let visible_before_commit = snapshot.all_nodes().unwrap().len();
    release_tx.send(()).unwrap();
    writer.join().unwrap();
    assert_eq!(visible_before_commit, 0);
    assert_eq!(store.read_open(|graph| graph.all_nodes().unwrap().len()), 1);
}

#[test]
fn persistent_graph_writers_enter_mutation_closures_serially() {
    let (_directory, store) = persistent_graph_store();
    let (first_entered_rx, first_release_tx, first) =
        spawn_held_writer(Arc::clone(&store), "First");
    first_entered_rx.recv().unwrap();
    let (second_entered_rx, second_release_tx, second) =
        spawn_held_writer(Arc::clone(&store), "Second");
    let overlapped = second_entered_rx
        .recv_timeout(Duration::from_millis(100))
        .is_ok();
    first_release_tx.send(()).unwrap();
    await_second_writer(overlapped, &second_entered_rx);
    second_release_tx.send(()).unwrap();
    first.join().unwrap();
    second.join().unwrap();
    assert!(!overlapped, "graph mutation closures must not overlap");
}

#[test]
fn stable_read_callbacks_can_enter_concurrently() {
    let store = Arc::new(GraphStore::new(GrafeoDB::new_in_memory()));
    let (first_entered_rx, first_release_tx, first) = spawn_held_stable_read(Arc::clone(&store));
    let first_entered = first_entered_rx
        .recv_timeout(Duration::from_secs(1))
        .is_ok();

    let (second_entered_rx, second_release_tx, second) = spawn_held_stable_read(Arc::clone(&store));
    let second_entered_before_first_release = first_entered
        && second_entered_rx
            .recv_timeout(Duration::from_secs(1))
            .is_ok();

    first_release_tx.send(()).unwrap();
    if !second_entered_before_first_release {
        let _ = second_entered_rx.recv_timeout(Duration::from_secs(1));
    }
    second_release_tx.send(()).unwrap();
    first.join().unwrap();
    second.join().unwrap();

    assert!(first_entered, "first stable read callback did not enter");
    assert!(
        second_entered_before_first_release,
        "stable read callbacks must overlap before either is released"
    );
}

#[test]
fn stale_plan_retries_without_losing_the_intervening_write() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let initial = store.plan(|_| Ok(())).unwrap();
    store
        .write(|graph| {
            graph.create_node_with_props(&["Intervening"], [])?;
            Ok(())
        })
        .unwrap();
    assert!(matches!(
        store
            .write_if_revision(initial.into_parts().0, |_| Ok(()))
            .unwrap(),
        super::ConditionalGraphWrite::Stale
    ));

    let (revision, (), _) = store.plan(|_| Ok(())).unwrap().into_parts();
    store
        .write_if_revision(revision, |graph| {
            graph.create_node_with_props(&["Retried"], [])?;
            Ok(())
        })
        .unwrap();
    assert_eq!(store.read_open(|graph| graph.all_nodes().unwrap().len()), 2);
}

#[test]
fn failed_optimistic_plan_retries_after_an_intervening_write() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let first = AtomicBool::new(true);
    let planned = store
        .plan(|graph| {
            if first.swap(false, Ordering::AcqRel) {
                store.write(|writer| writer.create_node_with_props(&["Intervening"], []))?;
                return Err(DbError::invalid_value(
                    "changed revision",
                    "a coherent read",
                ));
            }
            Ok(graph.all_nodes().unwrap().len())
        })
        .unwrap();
    assert_eq!(planned.into_parts().1, 1);
}

#[test]
fn failed_optimistic_plan_preserves_errors_from_an_unchanged_graph() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let calls = std::cell::Cell::new(0);
    let result = store.plan::<()>(|_| {
        calls.set(calls.get() + 1);
        Err(DbError::invalid_value(
            "missing body",
            "an available revision body",
        ))
    });
    assert!(result.err().unwrap().to_string().contains("missing body"));
    assert_eq!(calls.get(), 1);
}

#[test]
fn a_plan_that_fails_again_on_an_unchanged_graph_reports_its_error() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let calls = std::cell::Cell::new(0);
    let result = store.plan::<()>(|_| {
        calls.set(calls.get() + 1);
        if calls.get() == 1 {
            store.write(|writer| writer.create_node_with_props(&["Intervening"], []))?;
        }
        Err(DbError::invalid_value(
            "missing body",
            "an available revision body",
        ))
    });
    assert!(result.err().unwrap().to_string().contains("missing body"));
    assert_eq!(calls.get(), 2);
}

#[test]
fn a_write_that_panicked_ends_later_plans_with_an_error() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let write = std::panic::AssertUnwindSafe(|| {
        store.write_semantic_through_post_commit(|_| -> Result<()> { panic!() }, Ok, |()| 0)
    });
    assert!(std::panic::catch_unwind(write).is_err());

    for plan in [
        store.plan(|_| Ok(())).err(),
        store.plan_reserved(|_| Ok(())).err(),
    ] {
        assert!(plan.unwrap().to_string().contains("stopped midway"));
    }
}

#[test]
fn planner_does_not_hold_the_writer_gate() {
    let store = Arc::new(GraphStore::new(GrafeoDB::new_in_memory()));
    let (planner_started_tx, planner_started_rx) = mpsc::channel();
    let (release_planner_tx, release_planner_rx) = mpsc::channel();
    let pause_first_plan = Arc::new(AtomicBool::new(true));
    let planner_store = Arc::clone(&store);
    let planner = thread::spawn(move || {
        let revision = planner_store
            .plan(|_| {
                if pause_first_plan.swap(false, Ordering::AcqRel) {
                    planner_started_tx.send(()).unwrap();
                    release_planner_rx.recv().unwrap();
                }
                Ok(())
            })
            .unwrap()
            .into_parts()
            .0;
        assert_eq!(
            revision, 2,
            "the planner retries after the intervening writer advances the revision"
        );
    });
    planner_started_rx.recv().unwrap();

    let (writer_done_tx, writer_done_rx) = mpsc::channel();
    let writer_store = Arc::clone(&store);
    let writer = thread::spawn(move || {
        writer_store
            .write(|graph| {
                graph.create_node_with_props(&["Independent"], [])?;
                Ok(())
            })
            .unwrap();
        writer_done_tx.send(()).unwrap();
    });
    writer_done_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("independent writer commits while planner is paused outside the writer gate");
    release_planner_tx.send(()).unwrap();
    planner.join().unwrap();
    writer.join().unwrap();
}

fn write_then_fail(store: &GraphStore) -> Result<()> {
    store.write(|graph| {
        graph.create_node_with_props(
            &["Uncommitted"],
            [("kind", grafeo::Value::from("uncommitted"))],
        )?;
        Err(DbError::Grafeo("forced transaction failure".to_string()))
    })
}

fn rolled_back_property_index_is_empty(store: &GraphStore) -> bool {
    store.read_open(|graph| {
        graph
            .find_nodes_by_property("kind", &grafeo::Value::from("uncommitted"))
            .unwrap()
            .is_empty()
    })
}

fn spawn_pending_writer(
    store: Arc<GraphStore>,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>, thread::JoinHandle<()>) {
    let (changed_tx, changed_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer = thread::spawn(move || {
        store
            .write(|graph| {
                graph.create_node_with_props(&["Pending"], [])?;
                changed_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                Ok(())
            })
            .unwrap();
    });
    (changed_rx, release_tx, writer)
}

fn persistent_graph_store() -> (tempfile::TempDir, Arc<GraphStore>) {
    let directory = tempfile::tempdir().unwrap();
    let graph_path = directory.path().join("atomic.grafeo");
    let graph = GrafeoDB::open(graph_path).unwrap();
    (directory, Arc::new(GraphStore::new(graph)))
}

fn spawn_held_writer(
    store: Arc<GraphStore>,
    label: &'static str,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>, thread::JoinHandle<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let writer = thread::spawn(move || {
        store
            .write(|graph| {
                entered_tx.send(()).unwrap();
                release_rx.recv().unwrap();
                graph.create_node_with_props(&[label], [])?;
                Ok(())
            })
            .unwrap();
    });
    (entered_rx, release_tx, writer)
}

fn spawn_held_stable_read(
    store: Arc<GraphStore>,
) -> (mpsc::Receiver<()>, mpsc::Sender<()>, thread::JoinHandle<()>) {
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let reader = thread::spawn(move || {
        store
            .stable_read(|_| {
                entered_tx.send(()).unwrap();
                release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                Ok(())
            })
            .unwrap();
    });
    (entered_rx, release_tx, reader)
}

fn await_second_writer(overlapped: bool, entered: &mpsc::Receiver<()>) {
    if !overlapped {
        entered.recv().unwrap();
    }
}

/// T3.4 AC: a `wal_checkpoint` (`GraphStore::checkpoint`) run after a write
/// must not corrupt the graph — the written state survives a reopen, so the
/// periodic + at-open + on-shutdown checkpoint keeps on-disk state consistent
/// and bounded across sessions.
#[test]
fn checkpoint_persists_state_across_reopen() {
    let directory = tempfile::tempdir().unwrap();
    let graph_path = directory.path().join("maintenance.grafeo");

    {
        let store = GraphStore::new(GrafeoDB::open(&graph_path).unwrap());
        store
            .write(|graph| {
                graph.create_node_with_props(&["SemanticElement"], [])?;
                Ok(())
            })
            .unwrap();
        store
            .checkpoint()
            .expect("wal_checkpoint succeeds on populated graph");
    }

    let reopened = GraphStore::new(GrafeoDB::open(&graph_path).unwrap());
    let surviving = reopened.read_open(|graph| graph.all_nodes().unwrap().len());
    assert_eq!(surviving, 1, "written node survives checkpoint and reopen");
}

/// A full rewrite needs the most space exactly when the disk is short of it.
#[test]
fn a_checkpoint_refused_for_disk_space_does_not_make_the_next_one_write_everything() {
    let (_directory, store) = persistent_graph_store();
    store
        .write(|graph| {
            for number in 0..150_000_i64 {
                graph.create_node_with_props(&["Old"], [("number", number.into())])?;
            }
            Ok(())
        })
        .unwrap();
    store.checkpoint().unwrap();

    commit_semantic_entities(&store, 1, "New");
    let refused = grafeo_storage::file::space::with_free_space(Some(0), || store.checkpoint());
    assert!(matches!(
        refused,
        Err(DbError::Io(error)) if error.kind() == std::io::ErrorKind::StorageFull
    ));
    store.checkpoint().unwrap();

    let file = store.opened().file_manager().unwrap();
    let written = file.last_checkpoint_stats().unwrap();
    assert!(
        written.bytes_reused > written.bytes_written,
        "unchanged blocks are reused: {written:?}"
    );
}

#[test]
fn thousand_logical_entities_checkpoint_once_into_main_graph_file() {
    let directory = tempfile::tempdir().unwrap();
    let graph_path = directory.path().join("cadence.grafeo");
    let store = GraphStore::new(GrafeoDB::open(&graph_path).unwrap());

    commit_semantic_entities(&store, 999, "BeforeThreshold");
    assert_eq!(store.committed_semantic_entities(), 999);
    commit_semantic_entities(&store, 1, "AtThreshold");
    store.join_automatic_checkpoint();
    assert_eq!(store.committed_semantic_entities(), 0);

    let checkpoint_copy = directory.path().join("checkpoint-copy.grafeo");
    std::fs::copy(&graph_path, &checkpoint_copy).unwrap();
    let reopened = GrafeoDB::open(checkpoint_copy).unwrap();
    assert_eq!(
        reopened.all_nodes().unwrap().len(),
        2,
        "the threshold checkpoint writes committed nodes into the main container"
    );
}

fn pause_next_checkpoint(store: &GraphStore) -> (mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (entered, checkpoint_started) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    *store.work.checkpoint_probe.lock().unwrap() = Some(super::CheckpointProbe {
        entered,
        release: resume,
    });
    (checkpoint_started, release)
}

fn checkpoints_started(store: &GraphStore) -> usize {
    store.work.checkpoints_started.load(Ordering::Relaxed)
}

#[test]
fn due_commit_returns_while_background_checkpoint_is_paused() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    let (entered, release) = pause_next_checkpoint(&store);

    commit_semantic_entities(&store, super::SEMANTIC_ENTITIES_PER_CHECKPOINT, "Due");
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        store.committed_semantic_entities(),
        super::SEMANTIC_ENTITIES_PER_CHECKPOINT,
        "the commit returned before its checkpoint finished"
    );

    release.send(()).unwrap();
    store.join_automatic_checkpoint();
    assert_eq!(store.committed_semantic_entities(), 0);
    assert_eq!(checkpoints_started(&store), 1);
}

#[test]
fn due_commit_during_running_checkpoint_coalesces_into_one_more_run() {
    let store = Arc::new(GraphStore::new(GrafeoDB::new_in_memory()));
    let (entered, release) = pause_next_checkpoint(&store);
    commit_semantic_entities(&store, super::SEMANTIC_ENTITIES_PER_CHECKPOINT, "First");
    entered.recv_timeout(Duration::from_secs(2)).unwrap();

    store.schedule_automatic_checkpoint();
    assert_eq!(
        checkpoints_started(&store),
        1,
        "no second checkpoint starts"
    );

    let writing_store = Arc::clone(&store);
    let writer = thread::spawn(move || {
        commit_semantic_entities(
            &writing_store,
            super::SEMANTIC_ENTITIES_PER_CHECKPOINT,
            "Second",
        )
    });
    release.send(()).unwrap();
    writer.join().unwrap();
    store.join_automatic_checkpoint();
    store.join_automatic_checkpoint();

    assert_eq!(checkpoints_started(&store), 2);
    assert_eq!(store.committed_semantic_entities(), 0);
}

#[test]
fn explicit_checkpoint_and_close_wait_for_in_flight_background_checkpoint() {
    let store = Arc::new(GraphStore::new(GrafeoDB::new_in_memory()));
    let (entered, release) = pause_next_checkpoint(&store);
    commit_semantic_entities(&store, super::SEMANTIC_ENTITIES_PER_CHECKPOINT, "Due");
    entered.recv_timeout(Duration::from_secs(2)).unwrap();

    let explicit_store = Arc::clone(&store);
    let (explicit_done, explicit_finished) = mpsc::channel();
    let explicit = thread::spawn(move || {
        explicit_store.checkpoint().unwrap();
        explicit_done.send(()).unwrap();
    });
    assert!(
        explicit_finished
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    release.send(()).unwrap();
    explicit_finished
        .recv_timeout(Duration::from_secs(5))
        .unwrap();
    explicit.join().unwrap();

    let (entered, release) = pause_next_checkpoint(&store);
    commit_semantic_entities(&store, super::SEMANTIC_ENTITIES_PER_CHECKPOINT, "Again");
    entered.recv_timeout(Duration::from_secs(2)).unwrap();
    let (closed, close_finished) = mpsc::channel();
    let closing = thread::spawn(move || {
        drop(store);
        closed.send(()).unwrap();
    });
    assert!(
        close_finished
            .recv_timeout(Duration::from_millis(100))
            .is_err()
    );
    release.send(()).unwrap();
    close_finished.recv_timeout(Duration::from_secs(5)).unwrap();
    closing.join().unwrap();
}

#[test]
fn checkpoint_threshold_is_the_larger_of_floor_and_a_tenth_of_the_graph() {
    assert_eq!(super::checkpoint_threshold(0), 1_000);
    assert_eq!(super::checkpoint_threshold(10_000), 1_000);
    assert_eq!(super::checkpoint_threshold(100_000), 10_000);
}

#[test]
fn large_graph_defers_checkpoint_until_a_tenth_of_its_entities_changed() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    store.graph_entities.store(100_000, Ordering::Release);

    commit_semantic_entities(&store, 9_999, "BelowTenth");
    store.join_automatic_checkpoint();
    assert_eq!(checkpoints_started(&store), 0);
    commit_semantic_entities(&store, 1, "AtTenth");
    store.join_automatic_checkpoint();
    assert_eq!(checkpoints_started(&store), 1);
    assert_eq!(store.committed_semantic_entities(), 0);
}

#[test]
fn checkpoint_refreshes_the_cached_graph_entity_count() {
    let store = GraphStore::new(GrafeoDB::new_in_memory());
    commit_semantic_entities(&store, 1, "One");
    assert_eq!(store.graph_entities.load(Ordering::Acquire), 0);
    store.checkpoint().unwrap();
    assert_eq!(store.graph_entities.load(Ordering::Acquire), 1);
}

fn commit_semantic_entities(store: &GraphStore, count: usize, label: &str) {
    let outcome = store
        .write_semantic_through_post_commit(
            |graph| {
                graph.create_node_with_props(&[label], [])?;
                Ok(())
            },
            |()| Ok(count),
            |changed| *changed,
        )
        .unwrap();
    assert!(matches!(outcome, super::GraphPostCommit::Completed(_)));
}
