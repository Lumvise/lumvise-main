#![cfg(unix)]

use super::*;
use crate::{
    LocalPersistence, SemanticElement, SemanticOperation, SemanticPersistence,
    SemanticRelationship, SemanticResult,
};
use lumvise_resource_routing::InvocationControl;
use serde_json::json;

struct CompactionFixture {
    directory: tempfile::TempDir,
    database_path: PathBuf,
    graph_path: PathBuf,
}

impl CompactionFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let database_path = directory.path().join("fixture.db");
        let graph_path = directory.path().join("fixture.db.semantic.grafeo");
        let persistence = LocalPersistence::open(&database_path).unwrap();
        execute(
            &persistence,
            SemanticOperation::SyncStructure {
                project_root: "/compaction".into(),
                elements: vec![element("root"), element("child")],
                relationships: vec![relationship()],
            },
        );
        drop(persistence);
        Self {
            directory,
            database_path,
            graph_path,
        }
    }

    fn graph_config(&self) -> Config {
        Config::persistent(&self.graph_path)
            .without_max_property_size()
            .with_wal_durability(grafeo::DurabilityMode::NoSync)
    }

    fn churn(&self) {
        let graph = GrafeoDB::with_config(self.graph_config()).unwrap();
        let payload = "checkpoint payload ".repeat(100);
        let nodes: Vec<_> = (0..2_000)
            .map(|_| {
                graph
                    .create_node_with_props(&["Churn"], [("payload", payload.as_str())])
                    .unwrap()
            })
            .collect();
        graph.wal_checkpoint().unwrap();
        for node in nodes.into_iter().take(800) {
            graph.delete_node(node).unwrap();
        }
        graph.wal_checkpoint().unwrap();
        graph.close().unwrap();
        drop(graph);
        let graph = GrafeoDB::open_read_only(&self.graph_path).unwrap();
        let usage = GraphFileUsage::read(&graph).unwrap();
        eprintln!(
            "churn fixture: file={} used={} free={:.2}%",
            usage.file_bytes,
            usage.used_bytes,
            100.0 * (usage.file_bytes - usage.used_bytes) as f64 / usage.file_bytes as f64
        );
        assert!(usage.exceeds_threshold(), "fixture must exceed 30% free");
    }

    fn assert_no_staging_files(&self) {
        assert!(fs::read_dir(self.directory.path()).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".lumvise-graph-compaction-")
        }));
    }
}

struct FixedDiskSpace(u64);

impl StartupCheckpointEnvironment for FixedDiskSpace {
    fn available_bytes(&self, _directory: &Path) -> Result<u64> {
        Ok(self.0)
    }
}

struct RejectPackedCopy;

impl StartupCheckpointEnvironment for RejectPackedCopy {
    fn available_bytes(&self, _directory: &Path) -> Result<u64> {
        Ok(u64::MAX)
    }

    fn before_verify(&self, path: &Path) -> Result<()> {
        let copy = GrafeoDB::open(path).map_err(graph_error)?;
        copy.create_node(&["MustNeverBeInstalled"])
            .map_err(graph_error)?;
        copy.close().map_err(graph_error)
    }
}

struct StorageFullCheckpoint;

impl StartupCheckpointEnvironment for StorageFullCheckpoint {
    fn available_bytes(&self, _directory: &Path) -> Result<u64> {
        Ok(u64::MAX)
    }

    fn checkpoint(&self, _checkpoint: impl FnOnce() -> Result<()>) -> Result<()> {
        Err(std::io::Error::from(std::io::ErrorKind::StorageFull).into())
    }
}

struct FailAfterSwap;

impl StartupCheckpointEnvironment for FailAfterSwap {
    fn available_bytes(&self, _directory: &Path) -> Result<u64> {
        Ok(u64::MAX)
    }

    fn after_swap(&self) -> Result<()> {
        Err(DbError::invalid_value(
            "forced post-rename failure",
            "successful packed reopen",
        ))
    }
}

#[test]
fn startup_compaction_shrinks_churned_graph_and_preserves_semantic_reads() {
    let fixture = CompactionFixture::new();
    fixture.churn();
    let before = fs::metadata(&fixture.graph_path).unwrap().len();
    let persistence = LocalPersistence::open(&fixture.database_path).unwrap();
    persistence.core.maintenance().unwrap(); // first graph access runs startup compaction
    let after = fs::metadata(&fixture.graph_path).unwrap().len();
    assert!(
        after * 10 < before * 8,
        "startup must shrink graph: before={before}, after={after}"
    );
    assert_semantic_reads(&persistence);
    execute(
        &persistence,
        SemanticOperation::SyncStructure {
            project_root: "/compaction".into(),
            elements: vec![element("root"), element("child"), element("later")],
            relationships: vec![relationship()],
        },
    );
    drop(persistence);
    let reopened = LocalPersistence::open(&fixture.database_path).unwrap();
    assert_semantic_reads(&reopened);
    let later = execute(
        &reopened,
        SemanticOperation::Element {
            semantic_element_id: "later".into(),
        },
    );
    assert!(matches!(later, SemanticResult::Element(Some(actual)) if actual == element("later")));
    fixture.assert_no_staging_files();
    eprintln!(
        "startup compaction: before={before}, after={after}, reclaimed={}",
        before - after
    );
}

#[test]
fn below_threshold_preserves_graph_bytes_and_mtime() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("packed.grafeo");
    let graph = GrafeoDB::new_in_memory();
    graph
        .create_node_with_props(&["Kept"], [("name", "unchanged")])
        .unwrap();
    graph.save(&path).unwrap();
    let config = Config::persistent(&path);
    let graph = GrafeoDB::with_config(config.clone()).unwrap();
    let before = fs::read(&path).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    let graph =
        compact_graph_on_startup(graph, &config, &SystemStartupCheckpointEnvironment).unwrap();
    assert!(
        fs::read(&path).unwrap() == before,
        "below threshold must preserve graph bytes"
    );
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
    assert_eq!(graph.node_count().unwrap(), 1);
}

#[test]
fn failed_verification_preserves_original_and_allows_normal_open() {
    let fixture = CompactionFixture::new();
    fixture.churn();
    let config = fixture.graph_config();
    let graph = GrafeoDB::with_config(config.clone()).unwrap();
    let original_id = graph.file_manager().unwrap().database_id();
    let original_nodes = graph.node_count().unwrap();
    let graph = compact_graph_on_startup(graph, &config, &RejectPackedCopy).unwrap();
    assert_eq!(
        graph.file_manager().unwrap().database_id(),
        original_id,
        "failed verification must not replace the original database"
    );
    assert_eq!(graph.node_count().unwrap(), original_nodes);
    drop(graph);
    assert_semantic_reads(&LocalPersistence::open(&fixture.database_path).unwrap());
    fixture.assert_no_staging_files();
}

#[test]
fn insufficient_disk_skips_without_rewriting_original() {
    let fixture = CompactionFixture::new();
    fixture.churn();
    let config = fixture.graph_config();
    let graph = GrafeoDB::with_config(config.clone()).unwrap();
    let before = fs::read(&fixture.graph_path).unwrap();
    let modified = fs::metadata(&fixture.graph_path)
        .unwrap()
        .modified()
        .unwrap();
    let graph = compact_graph_on_startup(graph, &config, &FixedDiskSpace(0)).unwrap();
    assert!(
        fs::read(&fixture.graph_path).unwrap() == before,
        "insufficient disk must preserve graph bytes"
    );
    assert_eq!(
        fs::metadata(&fixture.graph_path)
            .unwrap()
            .modified()
            .unwrap(),
        modified
    );
    assert!(graph.node_count().unwrap() >= 2);
    fixture.assert_no_staging_files();
}

#[test]
fn startup_checkpoint_storage_full_skips_without_rewriting_original() {
    let fixture = CompactionFixture::new();
    fixture.churn();
    let config = fixture.graph_config();
    let graph = GrafeoDB::with_config(config.clone()).unwrap();
    let original_id = graph.file_manager().unwrap().database_id();
    let before = fs::read(&fixture.graph_path).unwrap();
    let graph = compact_graph_on_startup(graph, &config, &StorageFullCheckpoint).unwrap();
    assert_eq!(graph.file_manager().unwrap().database_id(), original_id);
    assert!(
        fs::read(&fixture.graph_path).unwrap() == before,
        "a deferred startup checkpoint must preserve graph bytes"
    );
    assert!(graph.node_count().unwrap() >= 2);
    fixture.assert_no_staging_files();
}

#[test]
fn post_rename_failure_restores_original_before_returning() {
    let fixture = CompactionFixture::new();
    fixture.churn();
    let config = fixture.graph_config();
    let graph = GrafeoDB::with_config(config.clone()).unwrap();
    let original_id = graph.file_manager().unwrap().database_id();
    let original_nodes = graph.node_count().unwrap();
    let graph = compact_graph_on_startup(graph, &config, &FailAfterSwap).unwrap();
    assert_eq!(graph.file_manager().unwrap().database_id(), original_id);
    assert_eq!(graph.node_count().unwrap(), original_nodes);
    drop(graph);
    assert_semantic_reads(&LocalPersistence::open(&fixture.database_path).unwrap());
    fixture.assert_no_staging_files();
}

#[test]
fn system_probe_reports_available_bytes_on_fixture_volume() {
    let directory = tempfile::tempdir().unwrap();
    assert!(available_disk_bytes(directory.path()).unwrap() > 0);
}

#[test]
fn startup_lock_prevents_another_opener_during_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.grafeo");
    let first = lock_graph_startup(&path).unwrap();
    assert!(lock_graph_startup(&path).is_err());
    drop(first);
    assert!(lock_graph_startup(&path).is_ok());
}

#[test]
fn dropped_startup_guard_releases_inherited_descriptor() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("graph.grafeo");
    let first = lock_graph_startup(&path).unwrap();
    let _inherited_descriptor = first.0.try_clone().unwrap();
    drop(first);
    let _next = lock_graph_startup(&path)
        .expect("an inherited descriptor must not retain the released startup lock");
}

#[test]
fn threshold_requires_strictly_more_than_thirty_percent_free() {
    assert!(
        !GraphFileUsage {
            file_bytes: 100,
            used_bytes: 70
        }
        .exceeds_threshold()
    );
    assert!(
        GraphFileUsage {
            file_bytes: 100,
            used_bytes: 69
        }
        .exceeds_threshold()
    );
}

fn assert_semantic_reads(persistence: &LocalPersistence) {
    for id in ["root", "child"] {
        let result = execute(
            persistence,
            SemanticOperation::Element {
                semantic_element_id: id.into(),
            },
        );
        assert!(
            matches!(result, SemanticResult::Element(Some(ref actual)) if actual == &element(id)),
            "{result:?}"
        );
    }
    let result = execute(
        persistence,
        SemanticOperation::RelationshipsFrom {
            semantic_element_id: "root".into(),
        },
    );
    assert!(
        matches!(result, SemanticResult::Relationships(ref edges) if edges == &[relationship()]),
        "{result:?}"
    );
}

fn execute(persistence: &LocalPersistence, operation: SemanticOperation) -> SemanticResult {
    persistence
        .execute(operation, &InvocationControl::sixty_seconds())
        .unwrap()
}

fn element(id: &str) -> SemanticElement {
    SemanticElement {
        revision_dependencies: Vec::new(),
        project_root: "/compaction".into(),
        semantic_element_id: id.into(),
        semantic_source_id: "source".into(),
        path: format!("src/{id}.rs"),
        element_kind: "file".into(),
        name: id.into(),
        parent_element_id: None,
        content_fingerprint: Some(format!("fp1:0000000000000001:{id}")),
        start_line: Some(1),
        end_line: Some(2),
        lifecycle: "active".into(),
        match_evidence: None,
        metadata: json!({"kept": true}),
    }
}

fn relationship() -> SemanticRelationship {
    SemanticRelationship {
        project_root: "/compaction".into(),
        source_element_id: "root".into(),
        target_element_id: "child".into(),
        relationship_kind: "calls".into(),
        label: "calls".into(),
        metadata: json!({"line": 2}),
    }
}
