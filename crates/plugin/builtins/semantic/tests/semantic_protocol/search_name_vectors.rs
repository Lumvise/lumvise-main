use super::{ONLINE_ROOT, index_batch, online_index_batch, success, support};
use ed25519_dalek::SigningKey;
use lumvise_plugin_runtime::PluginSystem;
use lumvise_plugin_semantic::{
    ELEMENT_TRIGGER_EXPORT_ID, INGEST_EXPORT_ID, PLUGIN_ID, SEARCH_EXPORT_ID,
};
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};
use support::{ControlledTestInvoke, MemoryCapabilityBroker, signed_install, system};

fn start_with_render_name_vector(workspace: &Path) -> PluginSystem {
    let (_, installed) = signed_install(workspace, &SigningKey::from_bytes(&[74; 32]));
    let broker = Arc::new(MemoryCapabilityBroker::default());
    let runtime = system(Arc::clone(&broker));
    runtime.install(&installed).expect("install");
    runtime.start(PLUGIN_ID).expect("start");
    success(
        runtime
            .invoke(
                PLUGIN_ID,
                INGEST_EXPORT_ID,
                broker.observe_fixture(online_index_batch()),
            )
            .expect("ingest"),
    );
    index_render_name(&runtime, &broker);
    runtime
}

fn index_render_name(runtime: &PluginSystem, broker: &MemoryCapabilityBroker) {
    *broker.embed_available.lock().expect("embed switch") = true;
    let change = json!({
        "project_root": ONLINE_ROOT, "base_revision": 0, "target_revision": 1,
        "changed": [{"entity_id": "fn:render", "entity_kind": "semantic_element", "disposition": "upserted"}]
    });
    let trigger = success(
        runtime
            .invoke(PLUGIN_ID, ELEMENT_TRIGGER_EXPORT_ID, change)
            .expect("index render name"),
    );
    assert_eq!(trigger["acknowledged"], true);
    let vectors = broker.element_name_vectors(ONLINE_ROOT);
    assert_eq!(vectors.len(), 1);
    assert_eq!(vectors[0].semantic_element_id, "fn:render");
}

fn search_project(runtime: &PluginSystem, request: Value) -> Value {
    success(
        runtime
            .invoke(PLUGIN_ID, SEARCH_EXPORT_ID, request)
            .expect("search the project"),
    )
}

#[test]
fn name_vector_search_returns_a_nonlexical_element() {
    let workspace = tempfile::tempdir().expect("workspace");
    let runtime = start_with_render_name_vector(workspace.path());
    // The fake vectorizer matches `render` and `graph` as substrings in both texts.
    let response = search_project(
        &runtime,
        json!({"query": "renderer graphing", "project_root": ONLINE_ROOT}),
    );
    assert_eq!(response["candidate_count"], 0);
    assert_eq!(response["mode"], "vector", "{response}");
    assert_eq!(
        response["results"][0]["element"]["semantic_element_id"],
        "fn:render"
    );
    runtime.stop(PLUGIN_ID).expect("stop");
}

#[test]
fn name_vectors_filtered_by_element_kind_report_ready() {
    let workspace = tempfile::tempdir().expect("workspace");
    let runtime = start_with_render_name_vector(workspace.path());
    let response = search_project(
        &runtime,
        json!({"query": "parser render", "project_root": ONLINE_ROOT, "element_kind": "file"}),
    );
    assert_eq!(response["mode"], "lexical_fallback");
    assert_eq!(response["index_state"], "ready", "{response}");
    assert_eq!(
        response["results"]
            .as_array()
            .expect("search results")
            .len(),
        1
    );
    assert_eq!(
        response["results"][0]["element"]["semantic_element_id"],
        "file:parser"
    );
    runtime.stop(PLUGIN_ID).expect("stop");
}

#[test]
fn rebuild_of_a_local_project_counts_names_without_embedding_them() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[75; 32]));
    let broker = Arc::new(MemoryCapabilityBroker::default());
    let runtime = system(Arc::clone(&broker));
    runtime.install(&installed).expect("install");
    runtime.start(PLUGIN_ID).expect("start");
    let batch = broker.observe_fixture(index_batch());
    success(
        runtime
            .invoke(PLUGIN_ID, INGEST_EXPORT_ID, batch)
            .expect("ingest"),
    );
    *broker.embed_available.lock().expect("embed switch") = true;
    let rebuilt = success(support::run_rebuild(
        &runtime,
        json!({"action": "start", "project_root": "/work/demo", "operation_id": "local", "mode": "full"}),
    ));
    assert_eq!(rebuilt["status"], "complete");
    assert_eq!(rebuilt["index_state"], "ready");
    assert_eq!(rebuilt["progress"]["names_completed"], 3);
    assert!(broker.embed_tasks().is_empty());
    assert!(broker.element_name_vectors("/work/demo").is_empty());
    runtime.stop(PLUGIN_ID).expect("stop");
}

#[test]
fn a_failed_rebuild_of_an_online_project_disables_its_name_vectors() {
    let workspace = tempfile::tempdir().expect("workspace");
    let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[77; 32]));
    let broker = Arc::new(MemoryCapabilityBroker::default());
    let runtime = system(Arc::clone(&broker));
    runtime.install(&installed).expect("install");
    runtime.start(PLUGIN_ID).expect("start");
    let batch = broker.observe_fixture(online_index_batch());
    success(
        runtime
            .invoke(PLUGIN_ID, INGEST_EXPORT_ID, batch)
            .expect("ingest"),
    );
    index_render_name(&runtime, &broker);
    broker.fail_store_operation("store_element_name_vectors");
    let rebuilt = success(support::run_rebuild(
        &runtime,
        json!({"action": "start", "project_root": ONLINE_ROOT, "operation_id": "names", "mode": "names"}),
    ));
    assert_eq!(rebuilt["status"], "failed");
    let response = search_project(
        &runtime,
        json!({"query": "render", "project_root": ONLINE_ROOT}),
    );
    assert_eq!(response["mode"], "lexical_fallback");
    assert_eq!(response["index_state"], "failed");
    runtime.stop(PLUGIN_ID).expect("stop");
}
