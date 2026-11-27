//! Cache regressions exercise the signed, long-lived plugin and count real host reads.
use super::super::*;
use lumvise_plugin_runtime::{
    PluginInvocationClass, PluginInvocationContext, PluginInvocationRequest, PluginSystem,
};
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

struct CachedAnalysisFixture {
    runtime: PluginSystem,
    broker: Arc<MemoryCapabilityBroker>,
    _workspace: tempfile::TempDir,
    next_request: AtomicUsize,
}

impl CachedAnalysisFixture {
    fn new() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[84; 32]));
        let broker = Arc::new(MemoryCapabilityBroker::default());
        let runtime = system(Arc::clone(&broker));
        runtime.install(&installed).unwrap();
        runtime.start(PLUGIN_ID).unwrap();
        Self {
            runtime,
            broker,
            _workspace: workspace,
            next_request: AtomicUsize::new(0),
        }
    }

    fn publish(&self, root: &str, mut batch: Value) {
        batch["project_root"] = json!(root);
        if root != "/work/demo" {
            namespace_fixture_elements(root, &mut batch);
        }
        success(
            self.runtime
                .invoke(
                    PLUGIN_ID,
                    INGEST_EXPORT_ID,
                    self.broker.observe_fixture(batch),
                )
                .unwrap(),
        );
    }

    fn analyze(&self, export: &str, root: &str, mut input: Value) -> Value {
        input["project_root"] = json!(root);
        let context = PluginInvocationContext::new(
            format!(
                "cache-test-{}",
                self.next_request.fetch_add(1, Ordering::Relaxed)
            ),
            "cache-test-owner",
            PluginInvocationClass::Foreground,
            Instant::now() + Duration::from_secs(60),
        );
        success(
            self.runtime
                .invoke_controlled(PluginInvocationRequest::new(
                    PLUGIN_ID, export, input, context,
                ))
                .unwrap(),
        )
    }
}

fn namespace_fixture_elements(root: &str, batch: &mut Value) {
    for element in batch["semantic_elements"].as_array_mut().unwrap() {
        element["semantic_element_id"] = json!(format!(
            "{root}:{}",
            element["semantic_element_id"].as_str().unwrap()
        ));
    }
    for edge in batch["semantic_relationships"].as_array_mut().unwrap() {
        for field in ["source_element_id", "target_element_id"] {
            edge[field] = json!(format!("{root}:{}", edge[field].as_str().unwrap()));
        }
    }
}

impl Drop for CachedAnalysisFixture {
    fn drop(&mut self) {
        self.runtime.stop(PLUGIN_ID).unwrap();
    }
}

#[test]
fn analysis_snapshot_cache_reuses_unchanged_revision() {
    let fixture = CachedAnalysisFixture::new();
    fixture.publish("/work/demo", index_batch());
    fixture.broker.reset_semantic_operation_counts();
    let first = fixture.analyze("search_graph", "/work/demo", json!({"query":"render"}));
    let second = fixture.analyze("search_graph", "/work/demo", json!({"query":"render"}));
    assert_eq!(
        first["matches"][0]["element"]["semantic_element_id"],
        "fn:render"
    );
    assert_eq!(second, first);
    assert_eq!(
        fixture
            .broker
            .semantic_operation_count("search_project_structure"),
        1
    );
    assert_eq!(
        fixture.broker.semantic_operation_count("semantic_revision"),
        3
    );
    let schema = fixture.analyze("get_graph_schema", "/work/demo", json!({}));
    assert_eq!(schema["element_kinds"]["function"], 2);
    assert_eq!(
        fixture.analyze("get_graph_schema", "/work/demo", json!({})),
        schema
    );
    fixture.analyze("check_index_coverage", "/work/demo", json!({}));
    assert_eq!(
        fixture.broker.semantic_operation_count("project_snapshot"),
        1
    );
}

#[test]
fn analysis_snapshot_cache_reloads_after_publication() {
    let fixture = CachedAnalysisFixture::new();
    fixture.publish("/work/demo", index_batch());
    fixture.broker.reset_semantic_operation_counts();
    let before = fixture.analyze("search_graph", "/work/demo", json!({"query":"cache_added"}));
    assert_eq!(before["total"], 0);
    let mut updated = index_batch();
    updated["semantic_elements"].as_array_mut().unwrap().push(json!({
        "semantic_source_id":"source-main", "semantic_element_id":"fn:cache-added",
        "path":"src/new.rs", "semantic_element_type":"function", "semantic_element_name":"cache_added"
    }));
    fixture.publish("/work/demo", updated);
    let after = fixture.analyze("search_graph", "/work/demo", json!({"query":"cache_added"}));
    assert_eq!(after["total"], 1);
    assert_eq!(after["matches"][0]["element"]["name"], "cache_added");
    assert!(after["commit_version"].as_i64().unwrap() > before["commit_version"].as_i64().unwrap());
    assert_eq!(
        fixture
            .broker
            .semantic_operation_count("search_project_structure"),
        2
    );
}

#[test]
fn analysis_snapshot_cache_evicts_the_least_recent_project_after_two_entries() {
    let fixture = CachedAnalysisFixture::new();
    for root in ["/work/a", "/work/b", "/work/c"] {
        fixture.publish(root, index_batch());
    }
    fixture.broker.reset_semantic_operation_counts();
    for root in ["/work/a", "/work/b", "/work/a", "/work/c", "/work/a"] {
        let result = fixture.analyze("search_graph", root, json!({"query":"render"}));
        assert_eq!(
            result["matches"][0]["element"]["semantic_element_id"],
            format!("{root}:fn:render")
        );
        fixture.analyze("get_graph_schema", root, json!({}));
    }
    assert_eq!(
        fixture
            .broker
            .semantic_operation_count("search_project_structure"),
        3
    );
    fixture.analyze("search_graph", "/work/b", json!({}));
    fixture.analyze("get_graph_schema", "/work/b", json!({}));
    assert_eq!(
        fixture
            .broker
            .semantic_operation_count("search_project_structure"),
        4
    );
    assert_eq!(
        fixture.broker.semantic_operation_count("project_snapshot"),
        4
    );
}

#[test]
fn analysis_snapshot_cache_shares_concurrent_misses() {
    let fixture = CachedAnalysisFixture::new();
    fixture.publish("/work/demo", index_batch());
    fixture.broker.reset_semantic_operation_counts();
    std::thread::scope(|scope| {
        let first = scope
            .spawn(|| fixture.analyze("search_graph", "/work/demo", json!({"query":"render"})));
        let second = scope
            .spawn(|| fixture.analyze("search_graph", "/work/demo", json!({"query":"render"})));
        assert_eq!(first.join().unwrap(), second.join().unwrap());
    });
    assert_eq!(
        fixture
            .broker
            .semantic_operation_count("search_project_structure"),
        1
    );
}

fn deep_tree_batch() -> Value {
    let mut batch = index_batch();
    batch["semantic_elements"] =
        json!((0..6).map(|depth| json!({
        "semantic_source_id":"source-main", "semantic_element_id":format!("node-{depth}"),
        "path":format!("node-{depth}.rs"), "semantic_element_type":"file",
        "semantic_element_name":format!("node-{depth}")
    })).collect::<Vec<_>>());
    batch["semantic_relationships"] = json!((0..5).map(|depth| json!({
        "source_element_id":format!("node-{depth}"), "target_element_id":format!("node-{}",depth + 1),
        "relationship_kind":"contains", "relationship_label":"contains"
    })).collect::<Vec<_>>());
    batch
}

#[test]
fn semantic_tree_defaults_to_three_and_marks_the_depth_limit() {
    let fixture = CachedAnalysisFixture::new();
    fixture.publish("/work/demo", deep_tree_batch());
    let tree = fixture.analyze(TREE_EXPORT_ID, "/work/demo", json!({}));
    assert_eq!(tree["max_depth"], 3);
    assert_eq!(tree["depth_limited"], true);
    assert_eq!(tree["total_nodes"], 4);
    let mut node = &tree["roots"][0];
    for depth in 0..=3 {
        assert_eq!(
            node["element"]["semantic_element_id"],
            format!("node-{depth}")
        );
        if depth < 3 {
            node = &node["children"][0];
        }
    }
    assert_eq!(node["children"], json!([]));
    let explicit = fixture.analyze(TREE_EXPORT_ID, "/work/demo", json!({"max_depth":5}));
    assert_eq!(explicit["total_nodes"], 6);
}
