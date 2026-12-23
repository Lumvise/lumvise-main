use super::*;
use crate::SemanticElement;
use serde_json::json;
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const RECOVERY_CHILD_DATABASE: &str = "LUMVISE_RECOVERY_CHECKPOINT_CHILD_DATABASE";
const DEFERRED_CHILD_DATABASE: &str = "LUMVISE_DEFERRED_CHECKPOINT_CHILD_DATABASE";

struct FixedStartupDisk(u64, AtomicUsize);

impl StartupCheckpointEnvironment for FixedStartupDisk {
    fn available_bytes(&self, directory: &Path) -> Result<u64> {
        assert!(directory.is_dir(), "probe must target the graph's volume");
        Ok(self.0)
    }

    fn checkpoint(&self, checkpoint: impl FnOnce() -> Result<()>) -> Result<()> {
        self.1.fetch_add(1, Ordering::SeqCst);
        checkpoint()
    }
}

enum FailedStartupCheckpoint {
    Io,
    StorageFull,
}

impl StartupCheckpointEnvironment for FailedStartupCheckpoint {
    fn available_bytes(&self, _directory: &Path) -> Result<u64> {
        Ok(u64::MAX)
    }

    fn checkpoint(&self, checkpoint: impl FnOnce() -> Result<()>) -> Result<()> {
        let error = grafeo_common::testing::crash::with_failure_at(1, checkpoint)
            .expect_err("fixture must reach a real Grafeo checkpoint failure");
        assert!(matches!(&error, DbError::Io(_)), "{error}");
        if matches!(self, Self::Io) {
            return Err(error);
        }
        // Exercise Grafeo's failed-write cleanup, then simulate the OS ENOSPC report.
        Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into())
    }
}

struct UnavailableStartupDisk;

impl StartupCheckpointEnvironment for UnavailableStartupDisk {
    fn available_bytes(&self, _directory: &Path) -> Result<u64> {
        Err(std::io::Error::other("disk probe unavailable").into())
    }
}

struct RecoveryCheckpointFixture {
    directory: tempfile::TempDir,
    database_path: PathBuf,
    original_wal: BTreeMap<PathBuf, Vec<u8>>,
}

impl RecoveryCheckpointFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join("recovery.db");
        run_recovery_child(
            "local::runtime::tests::open_checkpoints_recovered_wal_before_returning",
            RECOVERY_CHILD_DATABASE,
            &database_path,
        );
        let original_wal = recovery_wal_contents(&database_path);
        assert!(original_wal.values().any(|bytes| !bytes.is_empty()));
        Self {
            directory,
            database_path,
            original_wal,
        }
    }

    fn assert_wal_retained(&self) {
        let retained = recovery_wal_contents(&self.database_path);
        for (segment, bytes) in &self.original_wal {
            assert!(
                retained[segment].starts_with(bytes),
                "lost WAL bytes: {segment:?}"
            );
        }
    }

    fn assert_main_only_count(&self, expected: usize) {
        let copy = self.directory.path().join("main-only.grafeo");
        std::fs::copy(graph_path_for_database(&self.database_path), &copy).unwrap();
        let graph = GrafeoDB::open_read_only(copy).unwrap();
        assert_eq!(
            graph
                .find_nodes_by_property("semantic_element_id", &grafeo::Value::from("crash-file"))
                .unwrap()
                .len(),
            expected
        );
    }
}

fn run_recovery_child(test_name: &str, environment: &str, database_path: &Path) {
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test_name])
        .env(environment, database_path)
        .status()
        .unwrap();
    assert!(status.success(), "recovery child failed: {status}");
}

fn recovery_wal_contents(database_path: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let wal = graph_path_for_database(database_path).with_extension("grafeo.wal");
    std::fs::read_dir(wal)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                PathBuf::from(entry.file_name()),
                std::fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn assert_recovered_element(db: &DbCore) {
    let element = db
        .storage_manager()
        .semantic_storage()
        .element("crash-file")
        .unwrap()
        .expect("replayed WAL element must remain readable");
    assert_eq!(element.path, "src/crash.rs");
    assert_eq!(element.project_root, "/recovery");
    assert_eq!(
        element.content_fingerprint.as_deref(),
        Some("fp1:0000000000000001:crash")
    );
}

fn assert_startup_deferral_survives_exit(
    test_name: &str,
    environment: Arc<impl StartupCheckpointEnvironment + Send + Sync + 'static>,
) {
    if let Ok(database_path) = std::env::var(DEFERRED_CHILD_DATABASE) {
        let recovered =
            DbCore::open_composed(&database_path, Arc::new(SystemClock), environment).unwrap();
        assert_recovered_element(&recovered);
        // Drop would checkpoint and hide a broken deferral; exit with no destructors.
        std::process::exit(0);
    }
    let fixture = RecoveryCheckpointFixture::new();
    fixture.assert_main_only_count(0);
    run_recovery_child(test_name, DEFERRED_CHILD_DATABASE, &fixture.database_path);
    fixture.assert_wal_retained();
    fixture.assert_main_only_count(0);
    let recovered = DbCore::open_composed(
        &fixture.database_path,
        Arc::new(SystemClock),
        Arc::new(FixedStartupDisk(u64::MAX, AtomicUsize::new(0))),
    )
    .unwrap();
    assert_recovered_element(&recovered);
    fixture.assert_main_only_count(1);
}

#[test]
fn startup_low_disk_keeps_recovered_wal_for_a_later_checkpoint() {
    assert_startup_deferral_survives_exit(
        "local::runtime::tests::startup_low_disk_keeps_recovered_wal_for_a_later_checkpoint",
        Arc::new(FixedStartupDisk(64 * 1024 * 1024, AtomicUsize::new(0))),
    );
}

#[test]
fn startup_storage_full_after_probe_keeps_recovered_wal_for_a_later_checkpoint() {
    assert_startup_deferral_survives_exit(
        "local::runtime::tests::startup_storage_full_after_probe_keeps_recovered_wal_for_a_later_checkpoint",
        Arc::new(FailedStartupCheckpoint::StorageFull),
    );
}

#[test]
fn startup_non_storage_full_checkpoint_failure_surfaces_on_first_graph_access_and_retries() {
    let fixture = RecoveryCheckpointFixture::new();
    let db = DbCore::open_composed(
        &fixture.database_path,
        Arc::new(SystemClock),
        Arc::new(FailedStartupCheckpoint::Io),
    )
    .expect("graph startup is deferred past open");
    for _ in 0..2 {
        let error = db.graph.checkpoint().expect_err("startup step must fail");
        assert!(
            error.to_string().contains("injected failure at:"),
            "{error}"
        );
    }
    assert_eq!(
        db.graph.graph_opens(),
        1,
        "an opened graph is kept across retries"
    );
}

#[test]
fn open_and_relational_operations_never_touch_the_graph_file() {
    let fixture = RecoveryCheckpointFixture::new();
    let graph_path = graph_path_for_database(&fixture.database_path);
    let wal_before = recovery_wal_contents(&fixture.database_path);
    // A directory cannot be opened as a graph, so any graph access fails loudly.
    let backup = graph_path.with_extension("moved");
    std::fs::rename(&graph_path, &backup).unwrap();
    std::fs::create_dir(&graph_path).unwrap();
    let db = DbCore::open(&fixture.database_path).expect("open must not load the graph");
    db.persistent_settings()
        .set_json("app", "theme", &json!("dark"))
        .unwrap();
    db.latest_published_commit_version().unwrap();
    assert!(db.semantic_recovery_status().unwrap().is_none());
    assert_eq!(db.graph.graph_opens(), 0);
    assert!(
        db.graph.checkpoint().is_err(),
        "first graph access opens it"
    );
    assert_eq!(db.graph.graph_opens(), 1);
    drop(db);
    std::fs::remove_dir_all(&graph_path).unwrap();
    std::fs::rename(&backup, &graph_path).unwrap();
    assert_eq!(recovery_wal_contents(&fixture.database_path), wal_before);
}

#[test]
fn concurrent_first_graph_access_opens_the_graph_once() {
    let fixture = RecoveryCheckpointFixture::new();
    let db = Arc::new(DbCore::open(&fixture.database_path).unwrap());
    assert_eq!(db.graph.graph_opens(), 0);
    let barrier = Arc::new(std::sync::Barrier::new(8));
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let (db, barrier) = (Arc::clone(&db), Arc::clone(&barrier));
            std::thread::spawn(move || {
                barrier.wait();
                assert_recovered_element(&db);
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    assert_eq!(db.graph.graph_opens(), 1);
}

#[test]
fn releasing_loaded_data_waits_for_users_and_keeps_every_commit() {
    let fixture = RecoveryCheckpointFixture::new();
    let db = DbCore::open(&fixture.database_path).unwrap();
    assert_recovered_element(&db);
    let reader = db.graph.snapshot().unwrap();
    assert!(!db.graph.release_loaded_data(0), "a reader still uses it");
    assert!(
        !db.graph.release_loaded_data(usize::MAX),
        "little is loaded"
    );
    assert_eq!(db.graph.graph_opens(), 1);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(100));
            drop(reader);
        });
        assert!(db.graph.release_loaded_data(0), "short reads only delay it");
    });

    let rename = |path: &str| {
        let storage = db.storage_manager().semantic_storage();
        let mut element = storage.element("crash-file").unwrap().unwrap();
        element.path = path.into();
        storage.upsert_element(&element).unwrap();
    };
    rename("src/before.rs");
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for _ in 0..200 {
                    let storage = db.storage_manager().semantic_storage();
                    let element = storage.element("crash-file").unwrap().unwrap();
                    assert_eq!(element.path, "src/before.rs");
                }
            });
        }
        for _ in 0..200 {
            db.graph.release_loaded_data(0);
        }
    });
    assert!(db.graph.release_loaded_data(0));
    rename("src/after.rs");
    drop(db);
    let reopened = DbCore::open(&fixture.database_path).unwrap();
    let storage = reopened.storage_manager().semantic_storage();
    assert_eq!(
        storage.element("crash-file").unwrap().unwrap().path,
        "src/after.rs"
    );
}

#[test]
fn a_failed_reopen_is_repeated_by_the_next_access() {
    let fixture = RecoveryCheckpointFixture::new();
    let db = DbCore::open(&fixture.database_path).unwrap();
    assert_recovered_element(&db);
    let other_opener = crate::local::grafeo::compaction::lock_graph_startup(
        &graph_path_for_database(&fixture.database_path),
    )
    .unwrap();
    assert!(!db.graph.release_loaded_data(0), "it was not reopened");
    assert!(db.graph.checkpoint().is_err(), "the graph is unavailable");
    drop(other_opener);
    assert_recovered_element(&db);
}

#[test]
#[allow(deprecated)] // Raw store removal is intentional corruption for this regression.
fn storage_full_deferral_requires_a_readable_graph() {
    let graph = GraphStore::new(GrafeoDB::new_in_memory());
    graph.read_open(|database| {
        database.create_graph("unreadable").unwrap();
        database.set_current_graph(Some("unreadable")).unwrap();
        // Remove the selected store without resetting its context to simulate a bad read.
        assert!(database.store().unwrap().drop_graph("unreadable"));
    });
    let error = finish_startup_checkpoint(
        &graph,
        Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into()),
    )
    .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("expected readable recovered graph"),
        "{error}"
    );
}

#[test]
fn wal_measurement_counts_segments_and_treats_absence_as_zero() {
    let directory = tempfile::tempdir().unwrap();
    let graph = directory.path().join("graph.grafeo");
    std::fs::write(&graph, []).unwrap();
    let wal = directory.path().join("graph.grafeo.wal");
    let disk = FixedStartupDisk(256 * 1024 * 1024, AtomicUsize::new(0));
    assert_eq!(startup_wal_bytes(&wal).unwrap(), 0);
    assert!(startup_checkpoint_fits_disk(&graph, &wal, &disk).unwrap());
    std::fs::write(&wal, []).unwrap();
    assert_eq!(startup_wal_bytes(&wal).unwrap(), 0);
    assert!(startup_checkpoint_fits_disk(&graph, &wal, &disk).unwrap());
    std::fs::write(&wal, [0; 13]).unwrap();
    assert_eq!(startup_wal_bytes(&wal).unwrap(), 13);
    std::fs::remove_file(&wal).unwrap();
    std::fs::create_dir_all(wal.join("nested")).unwrap();
    std::fs::write(wal.join("one"), [0; 17]).unwrap();
    std::fs::write(wal.join("nested/two"), [0; 29]).unwrap();
    assert_eq!(startup_wal_bytes(&wal).unwrap(), 46);
}

#[test]
fn startup_checkpoint_admits_exact_threshold_and_two_gib_free() {
    let fixture = RecoveryCheckpointFixture::new();
    let graph_path = graph_path_for_database(&fixture.database_path);
    let graph = GraphStore::new(
        open_graph_database(&graph_path, &SystemStartupCheckpointEnvironment).unwrap(),
    );
    let graph_bytes = std::fs::metadata(&graph_path).unwrap().len();
    for (available, expected_checkpoints) in [
        (graph_bytes + 256 * 1024 * 1024 - 1, 0),
        (graph_bytes + 256 * 1024 * 1024, 1),
        (2 * 1024 * 1024 * 1024, 1),
    ] {
        let disk = FixedStartupDisk(available, AtomicUsize::new(0));
        checkpoint_graph_on_startup(&graph, &disk).unwrap();
        assert_eq!(disk.1.load(Ordering::SeqCst), expected_checkpoints);
    }
    fixture.assert_main_only_count(1);
}

#[test]
fn startup_checkpoint_skips_space_that_only_covers_wal() {
    let fixture = RecoveryCheckpointFixture::new();
    let graph_path = graph_path_for_database(&fixture.database_path);
    let wal_bytes: u64 = recovery_wal_contents(&fixture.database_path)
        .values()
        .map(|bytes| bytes.len() as u64)
        .sum();
    let available = wal_bytes + 64 * 1024 * 1024;
    assert!(available < std::fs::metadata(&graph_path).unwrap().len() + 256 * 1024 * 1024);
    let disk = FixedStartupDisk(available, AtomicUsize::new(0));
    let graph = GraphStore::new(open_graph_database(&graph_path, &disk).unwrap());
    checkpoint_graph_on_startup(&graph, &disk).unwrap();
    assert_eq!(
        disk.1.load(Ordering::SeqCst),
        0,
        "WAL-only space must defer"
    );
    fixture.assert_wal_retained();
    fixture.assert_main_only_count(0);
}

#[test]
fn unavailable_disk_probe_and_in_memory_checkpoint_keep_normal_behavior() {
    let fixture = RecoveryCheckpointFixture::new();
    let recovered = DbCore::open_composed(
        &fixture.database_path,
        Arc::new(SystemClock),
        Arc::new(UnavailableStartupDisk),
    )
    .unwrap();
    assert_recovered_element(&recovered);
    fixture.assert_main_only_count(1);
    let memory = GraphStore::new(GrafeoDB::new_in_memory());
    let disk = FixedStartupDisk(0, AtomicUsize::new(0));
    checkpoint_graph_on_startup(&memory, &disk).unwrap();
    assert_eq!(disk.1.load(Ordering::SeqCst), 1);
    assert!(DbCore::in_memory().is_ok());
}

#[test]
fn dropping_an_in_memory_database_removes_its_temporary_graph_files() {
    let db = DbCore::in_memory().unwrap();
    let path = db._temporary_graph.as_ref().unwrap().0.clone();
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    let siblings = || {
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&name))
            .count()
    };
    db.maintenance().unwrap(); // first graph access creates the graph file
    assert!(siblings() > 0, "the graph lives on disk while open");
    drop(db);
    assert_eq!(siblings(), 0, "graph file, WAL and locks are removed");
}

#[test]
fn startup_phase_preserves_success_and_failure() {
    assert_eq!(timed_startup_phase("test_success", || Ok(42)).unwrap(), 42);
    let error = timed_startup_phase::<()>("test_failure", || {
        Err(DbError::invalid_value("fixture", "readable database"))
    })
    .unwrap_err();
    assert!(error.to_string().contains("fixture"));
    assert!(error.to_string().contains("readable database"));
}

#[test]
fn graph_wal_syncs_once_per_commit() {
    assert_eq!(
        graph_config(Path::new("graph.grafeo")).wal_durability(),
        grafeo::DurabilityMode::Sync
    );
}

#[test]
fn open_checkpoints_recovered_wal_before_returning() {
    if let Ok(database_path) = std::env::var(RECOVERY_CHILD_DATABASE) {
        write_uncheckpointed_child(Path::new(&database_path));
    }

    let fixture = RecoveryCheckpointFixture::new();
    let recovered = DbCore::open(&fixture.database_path).unwrap();
    assert_recovered_element(&recovered);
    fixture.assert_main_only_count(1);
}

fn write_uncheckpointed_child(database_path: &Path) -> ! {
    let db = DbCore::open(database_path).unwrap();
    db.storage_manager()
        .semantic_storage()
        .upsert_element(&SemanticElement {
            revision_dependencies: Vec::new(),
            project_root: "/recovery".into(),
            semantic_element_id: "crash-file".into(),
            semantic_source_id: "source".into(),
            path: "src/crash.rs".into(),
            element_kind: "file".into(),
            name: "crash.rs".into(),
            parent_element_id: None,
            content_fingerprint: Some("fp1:0000000000000001:crash".into()),
            start_line: Some(1),
            end_line: Some(2),
            lifecycle: "active".into(),
            match_evidence: None,
            metadata: json!({}),
        })
        .unwrap();
    std::process::exit(0)
}
