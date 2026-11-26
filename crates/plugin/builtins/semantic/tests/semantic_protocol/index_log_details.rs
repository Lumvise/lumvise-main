use super::*;
use lumvise_plugin_runtime::PluginSystem;
use serde_json::{Value, json};

fn log_runtime() -> (tempfile::TempDir, PluginSystem) {
    let workspace = tempfile::tempdir().unwrap();
    let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[55; 32]));
    let runtime = system(Arc::new(MemoryCapabilityBroker::default()));
    runtime.install(&installed).unwrap();
    runtime.start(PLUGIN_ID).unwrap();
    (workspace, runtime)
}

fn write_details(runtime: &PluginSystem, log: Value) {
    success(
        runtime
            .invoke(PLUGIN_ID, RECORD_INDEX_LOG_EXPORT_ID, log)
            .unwrap(),
    );
}

#[test]
fn index_log_details_are_capped_without_changing_failure_count() {
    let (_workspace, runtime) = log_runtime();
    let failures: Vec<_> = (0..51)
        .map(|index| json!({"path":format!("{index}.rs"),"reason":"Permission denied"}))
        .collect();
    write_details(
        &runtime,
        json!({"provider_instance_id":"indexer","index_log_id":"partial",
        "status":"completed","project_root":"/work/demo","metrics":{"failures":51},"failures":failures}),
    );
    let latest = latest_details(&runtime);
    assert_capped_details(&latest);
    runtime.stop(PLUGIN_ID).unwrap();
}

#[test]
fn index_log_failure_details_remain_optional() {
    let (_workspace, runtime) = log_runtime();
    write_details(
        &runtime,
        json!({"provider_instance_id":"indexer","index_log_id":"old-caller",
        "status":"completed","project_root":"/work/demo"}),
    );
    assert!(latest_details(&runtime)["failures"].is_null());
    runtime.stop(PLUGIN_ID).unwrap();
}

fn latest_details(runtime: &PluginSystem) -> Value {
    let request = json!({"project_root":"/work/demo","provider_instance_id":"indexer"});
    success(
        runtime
            .invoke(PLUGIN_ID, LATEST_INDEX_LOG_EXPORT_ID, request)
            .unwrap(),
    )["index_log"]
        .clone()
}

fn assert_capped_details(latest: &Value) {
    assert_eq!(latest["metrics"]["failures"], 51);
    assert_eq!(latest["failures"].as_array().unwrap().len(), 50);
    assert_eq!(
        latest["failures"][0],
        json!({"path":"0.rs","reason":"Permission denied"})
    );
    assert_eq!(latest["failures"][49]["path"], "49.rs");
}
