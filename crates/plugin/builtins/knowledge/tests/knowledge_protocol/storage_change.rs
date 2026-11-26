use super::*;

#[test]
fn large_storage_change_batch_writes_every_live_event_without_dead_letters() {
    let workspace = tempfile::tempdir().expect("storage change workspace");
    let broker = Arc::new(MemoryStorageBroker::default());
    let system = Arc::new(start_packaged_knowledge(&workspace, broker.clone()));
    let app = lumvise_app_core::AppCore::in_memory_with_plugin_system(system.clone()).unwrap();
    app.host_capability_broker()
        .invoke(HostCapabilityRequest {
            plugin_id: "builtin.semantic".into(),
            invocation_id: "large-index-batch".into(),
            call_id: "seed-index-batch".into(),
            capability_id: "storage.semantic".into(),
            required_version: "^1.0.0".into(),
            input: serde_json::json!({"operation":"sync_structure", "project_root":"/project",
                "elements":(0..1201).map(|index| test_element(&format!("indexed-{index}"), "/project")).collect::<Vec<_>>(),
                "relationships":[]}),
        })
        .expect("publish one semantic index revision");

    let report = app.plugin_endpoints().run_change_hook_cycle(1).unwrap();
    let run = report
        .hooks
        .iter()
        .find(|run| {
            run.hook_name
                == format!("storage-trigger:{PLUGIN_ID}:{ELEMENT_TRIGGER_EXPORT_ID}:/project")
        })
        .expect("Knowledge storage-change delivery");
    assert_eq!(run.dead_lettered, 0, "storage change failed: {run:?}");
    assert_eq!(run.delivered, 1201);
    assert_eq!(run.retrying, 0);
    assert!(run.acknowledged);
    assert_eq!(broker.row_count(PLUGIN_ID, "knowledge_live_events"), 1201);
    let tables = broker.rows.lock().unwrap();
    let rows = &tables[&(PLUGIN_ID.into(), "knowledge_live_events".into())];
    for index in 0..1201 {
        let event = &rows[&format!("{}:\"indexed-{index}\"", run.target_revision)];
        assert_eq!(event["entityId"], format!("indexed-{index}"));
        assert_eq!(event["sourceId"], "/project");
        assert_eq!(event["eventKind"], "function.upserted");
    }
    drop(tables);
    system.stop(PLUGIN_ID).expect("stop Knowledge");
    system.uninstall(PLUGIN_ID).expect("uninstall Knowledge");
    make_tree_writable(workspace.path());
}

#[test]
fn storage_change_surfaces_a_failing_chunk_without_acknowledging_the_batch() {
    let workspace = tempfile::tempdir().expect("storage change failure workspace");
    let broker = Arc::new(MemoryStorageBroker::default());
    let system = start_packaged_knowledge(&workspace, broker.clone());
    broker.fail_operation_after("mutate_rows", 1);
    let outcome = system
        .invoke(
            PLUGIN_ID,
            ELEMENT_TRIGGER_EXPORT_ID,
            serde_json::json!({
                "project_root":"/project", "base_revision":0, "target_revision":1,
                "changed":(0..1201).map(|index| serde_json::json!({
                    "entity_id":format!("indexed-{index}"), "entity_kind":"semantic_element",
                    "disposition":"upserted"
                })).collect::<Vec<_>>()
            }),
        )
        .expect("invoke storage-change handler");
    assert!(matches!(outcome, WireOutcome::Failed { error }
        if error.code == "injected_write_failure" && !error.retryable));
    assert_eq!(broker.row_count(PLUGIN_ID, "knowledge_live_events"), 500);
    system.stop(PLUGIN_ID).expect("stop Knowledge");
    system.uninstall(PLUGIN_ID).expect("uninstall Knowledge");
    make_tree_writable(workspace.path());
}
