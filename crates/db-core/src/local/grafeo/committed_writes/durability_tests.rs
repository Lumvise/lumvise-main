use crate::local::grafeo::graph_reads::CommittedGraph;
use crate::{DbError, LocalPersistence, SemanticPersistence};
use std::sync::atomic::{AtomicBool, Ordering};

#[test]
fn graph_mutation_starts_with_a_durable_unresolved_publication() {
    let directory = tempfile::tempdir().unwrap();
    let local = LocalPersistence::open(directory.path().join("publication.db")).unwrap();
    let ready_during_write = AtomicBool::new(true);
    local
        .core
        .storage_manager()
        .semantic_storage()
        .commit_graph_write(|graph, _, _| {
            ready_during_write.store(
                SemanticPersistence::readiness(&local)?.ready,
                Ordering::Relaxed,
            );
            graph.create_node_with_props(&["DurablePublication"], [])?;
            Ok(())
        })
        .unwrap();
    assert!(!ready_during_write.load(Ordering::Relaxed));
    assert!(SemanticPersistence::readiness(&local).unwrap().ready);
}

#[test]
fn sql_publication_failure_cannot_be_cleared_by_an_unrelated_write() {
    let local = LocalPersistence::in_memory().unwrap();
    fail_sql_publication(&local);
    assert!(!SemanticPersistence::readiness(&local).unwrap().ready);
    let recovery = local.core.semantic_recovery_status().unwrap().unwrap();
    assert_eq!(recovery.state, "failed");
    assert!(
        recovery
            .failure_message
            .as_deref()
            .is_some_and(|message| message.contains("forced SQL publication failure")),
        "{recovery:?}"
    );
    let error = local
        .core
        .storage_manager()
        .semantic_storage()
        .commit_graph_write(|_, _, _| Ok(()))
        .unwrap_err();
    assert!(error.to_string().contains("publication") || error.to_string().contains("unresolved"));
    assert!(!SemanticPersistence::readiness(&local).unwrap().ready);
}

#[test]
fn reopening_finishes_a_publication_that_the_graph_contains() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publication.db");
    let local = LocalPersistence::open(&path).unwrap();
    publish_probe(&local).unwrap();
    fail_sql_publication(&local);
    drop(local);
    let local = LocalPersistence::open(&path).unwrap();
    assert!(SemanticPersistence::readiness(&local).unwrap().ready);
    assert_eq!(local.core.latest_published_commit_version().unwrap(), 2);
    assert_eq!(nodes_labelled(&local, "UnpublishedGraph"), 1);
    publish_probe(&local).unwrap();
    assert_eq!(local.core.latest_published_commit_version().unwrap(), 3);
}

#[test]
fn reopening_discards_a_publication_that_the_graph_does_not_contain() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publication.db");
    let local = LocalPersistence::open(&path).unwrap();
    publish_probe(&local).unwrap();
    {
        use crate::local::sql::commits::begin_semantic_commit;
        let sql = local.core.conn.write_conn();
        begin_semantic_commit(&sql).unwrap();
        // Nothing may follow it while its outcome is open.
        assert!(matches!(
            begin_semantic_commit(&sql),
            Err(DbError::UnresolvedCommit { .. })
        ));
    }
    drop(local);
    let local = LocalPersistence::open(&path).unwrap();
    assert!(SemanticPersistence::readiness(&local).unwrap().ready);
    assert_eq!(local.core.latest_published_commit_version().unwrap(), 1);
    publish_probe(&local).unwrap();
    assert_publication_probe_count(&local, 2);
}

#[test]
fn an_unfinished_commit_of_an_older_version_still_stops_the_start() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("publication.db");
    let local = LocalPersistence::open(&path).unwrap();
    fail_sql_publication(&local);
    drop(local);
    forget_graph_evidence(&path);
    assert!(matches!(
        LocalPersistence::open(&path),
        Err(DbError::UnresolvedCommit { .. })
    ));
}

/// Leaves the unfinished commit as versions without a publication marker wrote it.
fn forget_graph_evidence(path: &std::path::Path) {
    let changed = rusqlite::Connection::open(path)
        .unwrap()
        .execute(
            "UPDATE semantic_commits SET failure_message = NULL WHERE state IN ('pending', 'failed')",
            [],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

#[test]
fn a_rolled_back_publication_leaves_no_contents_of_its_own() {
    let local = LocalPersistence::in_memory().unwrap();
    let put = |sql: &rusqlite::Connection, name: &str| {
        sql.execute(
            "INSERT INTO artifact_blobs VALUES (?1, 'artifact', 'text/plain', x'00', '', '')",
            [name],
        )
        .unwrap()
    };
    put(&local.core.conn.write_conn(), "earlier");
    let storage = local.core.storage_manager().semantic_storage();
    let result: crate::Result<()> = storage.commit_prepared_graph_write_with_sql_start(
        storage.graph.plan(|_| Ok(())).unwrap(),
        |_| Ok(()),
        |sql, _| crate::local::sql::commits::begin_semantic_commit(sql),
        |sql, _| {
            put(sql, "staged");
            Ok(())
        },
        |_, _, _, ()| Err(DbError::Grafeo("forced graph failure".into())),
        |_, _| Ok(()),
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("forced graph failure")
    );
    assert!(SemanticPersistence::readiness(&local).unwrap().ready);
    let stored: Vec<String> = local
        .core
        .conn
        .read_conn()
        .prepare("SELECT content_ref FROM artifact_blobs")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(stored, ["earlier"]);
}

#[test]
fn a_commit_reaches_change_hooks_before_the_next_commit_can_start() {
    let local = std::sync::Arc::new(LocalPersistence::in_memory().unwrap());
    local.core.maintenance().unwrap();
    let publish = || {
        let local = std::sync::Arc::clone(&local);
        std::thread::spawn(move || publish_probe(&local).unwrap())
    };
    let published = || local.core.latest_published_commit_version().unwrap();
    let changes = local.core.change_buffer.lock().unwrap();
    let first = publish();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    // The in-memory fixture shares one connection, so wait for the published watermark instead.
    while local.core.graph.published_graph_watermark().unwrap().0 == 0 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    let second = publish();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(local.core.graph.published_graph_watermark().unwrap().0, 1);
    drop(changes);
    first.join().unwrap();
    second.join().unwrap();
    assert_eq!(published(), 2);
}

fn fail_sql_publication(local: &LocalPersistence) {
    let storage = local.core.storage_manager().semantic_storage();
    let initial = storage.graph.plan(|_| Ok(())).unwrap();
    let error = storage
        .commit_prepared_graph_write_with_sql(
            initial,
            |_| Ok(()),
            |graph, _, _, ()| {
                graph.create_node_with_props(&["UnpublishedGraph"], [])?;
                Ok(())
            },
            |_, _| Err(DbError::Grafeo("forced SQL publication failure".into())),
        )
        .unwrap_err();
    assert!(error.to_string().contains("forced SQL publication failure"));
}

#[test]
fn a_matched_backup_opens_separately_while_the_interrupted_store_stays_fenced() {
    let original = tempfile::tempdir().unwrap();
    let copies = tempfile::tempdir().unwrap();
    let path = original.path().join("publication.db");
    let backup = copies.path().join("before-interruption");
    let recovery = copies.path().join("recovered");
    let local = LocalPersistence::open(&path).unwrap();
    publish_probe(&local).unwrap();
    drop(local);
    copy_stopped_instance(original.path(), &backup);

    let interrupted = LocalPersistence::open(&path).unwrap();
    fail_sql_publication(&interrupted);
    drop(interrupted);
    forget_graph_evidence(&path);
    copy_stopped_instance(&backup, &recovery);
    let restored = LocalPersistence::open(recovery.join("publication.db")).unwrap();
    assert_publication_probe_count(&restored, 1);
    publish_probe(&restored).unwrap();
    assert_publication_probe_count(&restored, 2);
    assert!(matches!(
        LocalPersistence::open(&path),
        Err(DbError::UnresolvedCommit { .. })
    ));
    let untouched_backup = LocalPersistence::open(backup.join("publication.db")).unwrap();
    assert_publication_probe_count(&untouched_backup, 1);
}

fn copy_stopped_instance(source: &std::path::Path, destination: &std::path::Path) {
    std::fs::create_dir(destination).unwrap();
    for entry in std::fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_stopped_instance(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// One publication of a single node, the unit every WAL failure case injects into.
fn publish_probe(local: &LocalPersistence) -> crate::Result<()> {
    local
        .core
        .storage_manager()
        .semantic_storage()
        .commit_graph_write(|graph, _, _| {
            graph.create_node_with_props(&["NeverAccepted"], [])?;
            Ok(())
        })
}

// Grafeo 0.6 reaches two returned-error WAL points during a publication (`wal:write`, `wal:sync`);
// `wal:dir_sync` and `wal:truncate` need a segment rotation or a partial frame and are not reachable
// here. The loop walks every call number until the publication completes, so a point added or
// removed upstream changes the observed list and fails the assertion instead of passing vacuously.
#[test]
fn returned_wal_errors_never_acknowledge_a_durable_publication() {
    use grafeo_common::testing::crash::with_failure_at;
    let mut hit_points = Vec::new();
    for call in 1..=16 {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("uncertain.db");
        let local = LocalPersistence::open(&path).unwrap();
        // Startup is lazy; finish it so the injected failure lands in the publication.
        local.core.maintenance().unwrap();
        let Err(error) = with_failure_at(call, || publish_probe(&local)) else {
            assert!(SemanticPersistence::readiness(&local).unwrap().ready);
            break;
        };
        let message = error.to_string();
        let point = ["wal:write", "wal:sync"]
            .into_iter()
            .find(|point| message.contains(&format!("injected failure at: {point}")))
            .unwrap_or_else(|| panic!("call {call}: not an injected WAL failure: {message}"));
        hit_points.push(point);
        if point == "wal:write" {
            assert!(message.contains("GRAFEO-T009"), "{message}");
            assert_verified_wal_rollback(local, &path);
            continue;
        }
        assert!(message.contains("GRAFEO-T010"), "{message}");
        assert!(
            !SemanticPersistence::readiness(&local).unwrap().ready,
            "{point}: a failed WAL must not acknowledge the publication"
        );
        let unrelated = publish_probe(&local).unwrap_err().to_string();
        assert!(
            unrelated.contains("publication") || unrelated.contains("unresolved"),
            "{point}: {unrelated}"
        );
        drop(local);
        // Whether the unsynced publication survived is open; both halves must agree on it.
        let reopened = LocalPersistence::open(&path).unwrap();
        assert_graph_matches_published_commits(&reopened, point);
        publish_probe(&reopened).unwrap();
    }
    assert_eq!(hit_points, ["wal:write", "wal:sync"]);
}

fn assert_verified_wal_rollback(local: LocalPersistence, path: &std::path::Path) {
    let unresolved: i64 = rusqlite::Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM semantic_commits WHERE state IN ('pending', 'failed')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(unresolved, 0, "WAL rollback must release its SQL fence");
    assert!(SemanticPersistence::readiness(&local).unwrap().ready);
    assert_publication_probe_count(&local, 0);
    publish_probe(&local).expect("a verified WAL rollback must allow the next write");
    drop(local);
    let reopened = LocalPersistence::open(path).expect("a verified WAL rollback must allow reopen");
    assert_publication_probe_count(&reopened, 1);
}

fn assert_publication_probe_count(local: &LocalPersistence, expected: usize) {
    assert_eq!(
        nodes_labelled(local, "NeverAccepted"),
        expected,
        "only accepted publications may survive"
    );
}

/// For databases in which every commit published one probe node.
fn assert_graph_matches_published_commits(local: &LocalPersistence, context: &str) {
    assert!(
        SemanticPersistence::readiness(local).unwrap().ready,
        "{context}"
    );
    assert_eq!(
        nodes_labelled(local, "NeverAccepted") as i64,
        local.core.latest_published_commit_version().unwrap(),
        "{context}: SQL and graph must agree on the interrupted publication"
    );
}

fn nodes_labelled(local: &LocalPersistence, label: &str) -> usize {
    local.core.graph.read_open(|database| {
        let snapshot = database.committed_snapshot().unwrap();
        snapshot
            .nodes_by_label(label, snapshot.view())
            .unwrap()
            .len()
    })
}

#[test]
fn a_process_exit_after_the_graph_commit_is_finished_by_the_next_start() {
    let directory = tempfile::Builder::new()
        .prefix("lumvise-publication-crash-")
        .tempdir()
        .unwrap();
    let path = directory.path().join("publication.db");
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "local::grafeo::committed_writes::durability_tests::exit_after_graph_commit",
            "--exact",
            "--ignored",
        ])
        .env("LUMVISE_PUBLICATION_CRASH_FIXTURE", &path)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let local = LocalPersistence::open(&path).unwrap();
    assert!(SemanticPersistence::readiness(&local).unwrap().ready);
    assert_eq!(nodes_labelled(&local, "DurableButUnpublished"), 1);
    assert_eq!(local.core.latest_published_commit_version().unwrap(), 1);
}

#[test]
#[ignore = "invoked only by its parent with an isolated new database"]
fn exit_after_graph_commit() {
    let path =
        std::path::PathBuf::from(std::env::var_os("LUMVISE_PUBLICATION_CRASH_FIXTURE").unwrap());
    assert!(path.is_absolute() && !path.exists());
    assert!(
        path.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("lumvise-publication-crash-")
    );
    let local = LocalPersistence::open(&path).unwrap();
    let storage = local.core.storage_manager().semantic_storage();
    let initial = storage.graph.plan(|_| Ok(())).unwrap();
    let result = storage.commit_prepared_graph_write_with_sql(
        initial,
        |_| Ok(()),
        |graph, _, _, ()| {
            graph.create_node_with_props(&["DurableButUnpublished"], [])?;
            Ok(())
        },
        |_, _| std::process::exit(0),
    );
    panic!("expected exit after graph commit, got {result:?}");
}

// Each crash point Grafeo 0.6 exposes during a publication is hit in a child process that exits
// inside the panic hook, so no `Drop` runs a clean close. After every crash the database must open
// and hold the whole publication or none of it, in SQL and graph alike, and accept the next one.
#[test]
fn every_crash_during_a_publication_is_settled_by_the_next_start() {
    let mut crash_points = Vec::new();
    for crash_at in 1..=32 {
        let directory = tempfile::Builder::new()
            .prefix("lumvise-wal-crash-")
            .tempdir()
            .unwrap();
        let path = directory.path().join("publication.db");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "local::grafeo::committed_writes::durability_tests::crash_during_publication",
                "--exact",
                "--ignored",
                "--nocapture",
            ])
            .env("LUMVISE_WAL_CRASH_FIXTURE", &path)
            .env("LUMVISE_WAL_CRASH_AT", crash_at.to_string())
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success() {
            assert!(stderr.contains("publication completed"), "{stderr}");
            break;
        }
        assert_eq!(output.status.code(), Some(42), "{stderr}");
        let point = stderr
            .lines()
            .find_map(|line| {
                line.split_once("crash injection at: ")
                    .map(|(_, point)| point.trim())
            })
            .unwrap_or_else(|| panic!("crash {crash_at} did not name its point: {stderr}"))
            .to_owned();
        let local =
            LocalPersistence::open(&path).unwrap_or_else(|error| panic!("{point}: {error}"));
        assert_graph_matches_published_commits(&local, &point);
        publish_probe(&local).unwrap();
        assert_graph_matches_published_commits(&local, &point);
        crash_points.push(point);
    }
    for required in ["wal:after_frame", "wal:after_sync"] {
        assert!(
            crash_points.iter().any(|point| point == required),
            "{required} never fired: {crash_points:?}"
        );
    }
}

#[test]
#[ignore = "invoked only by its parent with an isolated new database"]
fn crash_during_publication() {
    let path = std::path::PathBuf::from(std::env::var_os("LUMVISE_WAL_CRASH_FIXTURE").unwrap());
    assert!(path.is_absolute() && !path.exists());
    assert!(
        path.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("lumvise-wal-crash-")
    );
    let crash_at = std::env::var("LUMVISE_WAL_CRASH_AT")
        .unwrap()
        .parse()
        .unwrap();
    let local = LocalPersistence::open(&path).unwrap();
    local.core.maintenance().unwrap();
    std::panic::set_hook(Box::new(|info| {
        eprintln!("{info}");
        std::process::exit(42);
    }));
    grafeo_common::testing::crash::enable_crash_at(crash_at);
    publish_probe(&local).unwrap();
    eprintln!("publication completed");
}

fn sample_archive_for(project_root: &str) -> crate::SemanticArchive {
    let source = LocalPersistence::in_memory().unwrap();
    let control = lumvise_resource_routing::InvocationControl::sixty_seconds();
    let project_id = source
        .core
        .storage_manager()
        .project_identity(project_root)
        .unwrap()
        .project_id;
    let element = crate::SemanticElement {
        revision_dependencies: Vec::new(),
        project_root: project_root.into(),
        semantic_element_id: "archived-file".into(),
        semantic_source_id: "source".into(),
        path: "main.rs".into(),
        element_kind: "file".into(),
        name: "main.rs".into(),
        parent_element_id: None,
        content_fingerprint: None,
        start_line: None,
        end_line: None,
        lifecycle: "active".into(),
        match_evidence: None,
        metadata: serde_json::json!({}),
    };
    let publication = crate::SemanticRevisionPublication {
        operation_id: "archive-seed".into(),
        producer_base: None,
        project_root: project_root.into(),
        project_id,
        selection_id: "working".into(),
        source_context: "main".into(),
        expected: crate::SemanticSelectionExpectation::default(),
        structure: Some(crate::SemanticRevisionStructure {
            partition: None,
            elements: vec![element],
            relationships: vec![],
        }),
        artifacts: vec![],
        removed_artifact_ids: vec![],
        source_anchor: None,
    };
    source
        .core
        .storage_manager()
        .semantic_storage()
        .publish_revisions(&publication)
        .unwrap();
    let crate::SemanticResult::ProjectArchive(archive) = SemanticPersistence::execute(
        &source,
        crate::SemanticOperation::ProjectArchive {
            project_root: project_root.into(),
        },
        &control,
    )
    .unwrap() else {
        panic!("expected exported archive");
    };
    assert!(archive.revision_state.is_some());
    archive
}

#[test]
fn a_rolled_back_or_uncommitted_archive_restore_keeps_existing_project_lineage() {
    use grafeo_common::testing::crash::with_failure_at;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("restore-rollback.db");
    let root = "/restore-target";
    let archive = sample_archive_for(root);
    let local = LocalPersistence::open(&path).unwrap();
    local.core.maintenance().unwrap();
    let existing = local
        .core
        .storage_manager()
        .project_identity(root)
        .unwrap()
        .project_id;
    assert_ne!(existing, archive.project_id);

    // 1. A verified Grafeo rollback during archive restore must leave the existing lineage intact.
    let err = with_failure_at(1, || {
        local
            .core
            .storage_manager()
            .semantic_storage()
            .restore_semantic_archive(&archive)
    })
    .unwrap_err();
    assert!(err.to_string().contains("wal:write"), "{err}");
    assert!(SemanticPersistence::readiness(&local).unwrap().ready);
    assert_eq!(
        local
            .core
            .storage_manager()
            .project_identity(root)
            .unwrap()
            .project_id,
        existing
    );

    // 2. A crash before the graph commit settles as discarded and keeps the existing lineage.
    {
        use crate::local::sql::commits::{
            PendingProjectIdentityRestore, begin_semantic_commit_for_restore,
        };
        let sql = local.core.conn.write_conn();
        begin_semantic_commit_for_restore(
            &sql,
            archive.revision_state.as_ref().unwrap().commit_version,
            &PendingProjectIdentityRestore {
                project_root: root.into(),
                project_id: archive.project_id.clone(),
            },
        )
        .unwrap();
    }
    drop(local);
    let reopened = LocalPersistence::open(&path).unwrap();
    assert!(SemanticPersistence::readiness(&reopened).unwrap().ready);
    assert_eq!(
        reopened
            .core
            .storage_manager()
            .project_identity(root)
            .unwrap()
            .project_id,
        existing
    );
}

#[test]
fn reopening_finishes_an_interrupted_archive_restore_and_updates_project_lineage() {
    use crate::local::sql::commits::{
        PendingProjectIdentityRestore, begin_semantic_commit_for_restore,
    };
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("restore-interrupted.db");
    let root = "/restore-target";
    let archive = sample_archive_for(root);
    let local = LocalPersistence::open(&path).unwrap();
    local.core.maintenance().unwrap();
    let existing = local
        .core
        .storage_manager()
        .project_identity(root)
        .unwrap()
        .project_id;
    assert_ne!(existing, archive.project_id);

    // Simulate a crash after the graph commit wrote the restored rows and marker, before SQL publish.
    let storage = local.core.storage_manager().semantic_storage();
    let incoming = archive.revision_state.as_ref().unwrap();
    let restore = PendingProjectIdentityRestore {
        project_root: root.into(),
        project_id: archive.project_id.clone(),
    };
    let prepare = |graph: &crate::local::grafeo::indexed_graph::IndexedGraph| {
        let before = storage.load_revisions(graph, root)?;
        let after = before.state.merge_archive(incoming, 1)?;
        let projection = crate::local::grafeo::graph_rows::RevisionProjection::prepare_restore(
            graph,
            &before.state,
            &after,
            before.adopted,
        )?;
        Ok((projection, before.prepare_archive_restore(&after)?))
    };
    let initial = storage.graph.plan(&prepare).unwrap();
    let err = storage
        .commit_prepared_graph_write_with_sql_start(
            initial,
            prepare,
            |sql, _| begin_semantic_commit_for_restore(sql, incoming.commit_version, &restore),
            |_, _| Ok(()),
            |graph, version, collector, (projection, rows)| {
                projection.apply(graph, version, collector)?;
                rows.apply(graph, version)
            },
            |_, _| Err(DbError::Grafeo("forced SQL publish failure".into())),
        )
        .unwrap_err();
    assert!(err.to_string().contains("forced SQL publish failure"));
    // Before reopen, the failed SQL publish has not altered the existing lineage.
    assert_eq!(
        local
            .core
            .storage_manager()
            .project_identity(root)
            .unwrap()
            .project_id,
        existing
    );
    drop(local);

    // Startup sees the marker in the graph, finishes the commit, and applies the archive's lineage.
    let reopened = LocalPersistence::open(&path).unwrap();
    assert!(SemanticPersistence::readiness(&reopened).unwrap().ready);
    assert_eq!(
        reopened
            .core
            .storage_manager()
            .project_identity(root)
            .unwrap()
            .project_id,
        archive.project_id
    );
    let history = reopened
        .core
        .storage_manager()
        .semantic_storage()
        .revision_history(root)
        .unwrap();
    assert_eq!(history.project_id, archive.project_id);
}
