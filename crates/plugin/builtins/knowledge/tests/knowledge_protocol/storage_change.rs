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
    let events: std::collections::BTreeMap<_, _> = rows
        .values()
        .map(|event| (event["entityId"].as_str().unwrap(), event))
        .collect();
    for index in 0..1201 {
        let event = events[format!("indexed-{index}").as_str()];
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

#[test]
fn live_events_stay_in_order_when_the_revision_gains_a_digit() {
    let workspace = tempfile::tempdir().expect("live event order workspace");
    let broker = Arc::new(MemoryStorageBroker::default());
    let system = start_packaged_knowledge(&workspace, broker.clone());
    // A full table written before keys were ordered: its rows must count as the oldest.
    broker.rows.lock().unwrap().insert(
        (PLUGIN_ID.into(), "knowledge_live_events".into()),
        (0..10_000)
            .map(|index| {
                let id = format!("old-{index:04}");
                (
                    format!("999:\"{id}\""),
                    serde_json::json!({"changeId": format!("999:{id}"), "entityId": id}),
                )
            })
            .collect(),
    );
    let mut cursor = serde_json::json!("999:old-9999");
    for revision in [999, 1_000] {
        let entity_id = format!("changed-at-{revision}");
        let outcome = system
            .invoke(
                PLUGIN_ID,
                ELEMENT_TRIGGER_EXPORT_ID,
                serde_json::json!({
                    "project_root": "/project", "base_revision": 0, "target_revision": revision,
                    "changed": [{"entity_id": entity_id, "entity_kind": "semantic_element",
                        "disposition": "upserted"}]
                }),
            )
            .expect("invoke storage-change handler");
        assert!(matches!(outcome, WireOutcome::Succeeded { .. }));
        let outcome = system
            .invoke(
                PLUGIN_ID,
                HTTP_EVENTS_EXPORT_ID,
                serde_json::json!({
                    "method": "GET", "path": "/api/knowledge/events", "path_parameters": {},
                    "query": {"cursor": cursor}, "body": null, "body_size_bytes": 0
                }),
            )
            .expect("poll live events");
        let WireOutcome::Succeeded { value } = outcome else {
            panic!("live event poll failed: {outcome:?}")
        };
        let events = value["events"].as_array().unwrap();
        assert_eq!(events.len(), 1, "after {cursor}: {events:?}");
        assert_eq!(events[0]["data"]["entityId"], entity_id);
        cursor = value["next_cursor"].clone();
    }
    assert_eq!(broker.row_count(PLUGIN_ID, "knowledge_live_events"), 10_000);
    system.stop(PLUGIN_ID).expect("stop Knowledge");
    system.uninstall(PLUGIN_ID).expect("uninstall Knowledge");
    make_tree_writable(workspace.path());
}
