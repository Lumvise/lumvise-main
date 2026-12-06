use super::*;
use lumvise_plugin_runtime::PluginSystem;
use serde_json::{Value, json};

struct DependencyBudgetFixture {
    runtime: PluginSystem,
    _workspace: tempfile::TempDir,
}

impl DependencyBudgetFixture {
    fn new(batch: Value) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[85; 32]));
        let broker = Arc::new(MemoryCapabilityBroker::default());
        let runtime = system(broker.clone());
        runtime.install(&installed).unwrap();
        runtime.start(PLUGIN_ID).unwrap();
        success(
            runtime
                .invoke(PLUGIN_ID, INGEST_EXPORT_ID, broker.observe_fixture(batch))
                .unwrap(),
        );
        Self {
            runtime,
            _workspace: workspace,
        }
    }

    fn invoke(&self, mut input: Value) -> WireOutcome {
        input["semantic_element_id"] = input
            .get("semantic_element_id")
            .cloned()
            .unwrap_or(json!("fn:root"));
        input["direction"] = json!("dependents");
        self.runtime
            .invoke(PLUGIN_ID, DEPENDENCY_TREE_EXPORT_ID, input)
            .unwrap()
    }
}

impl Drop for DependencyBudgetFixture {
    fn drop(&mut self) {
        self.runtime.stop(PLUGIN_ID).unwrap();
    }
}

fn wide_dependency_fixture(width: usize) -> Value {
    let mut batch = index_batch();
    let names = ["root".to_owned(), "far".to_owned()]
        .into_iter()
        .chain((0..width).map(|index| format!("near-{index:04}")));
    batch["semantic_elements"] = names.map(|name| json!({
        "semantic_source_id":"source-main", "semantic_element_id":format!("fn:{name}"),
        "path":"src/budget.rs", "semantic_element_type":"function", "semantic_element_name":name
    })).collect();
    let edges = (0..width)
        .map(|index| (format!("near-{index:04}"), "root".to_owned()))
        .chain([("far".to_owned(), "near-0000".to_owned())]);
    batch["semantic_relationships"] = edges.map(|(source, target)| json!({
        "source_element_id":format!("fn:{source}"), "target_element_id":format!("fn:{target}"),
        "relationship_kind":"calls", "relationship_label":"calls"
    })).collect();
    batch
}

fn emitted_dependency_nodes(response: &Value) -> Vec<&Value> {
    let mut nodes = vec![&response["root"]];
    let mut cursor = 0;
    while cursor < nodes.len() {
        let node = nodes[cursor];
        for field in ["dependencies", "dependents"] {
            nodes.extend(
                node[field]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|branch| &branch["node"]),
            );
        }
        cursor += 1;
    }
    nodes
}

#[test]
fn dependency_tree_default_budget_keeps_near_nodes_and_marks_every_cut_parent() {
    let fixture = DependencyBudgetFixture::new(wide_dependency_fixture(2001));
    let response = success(fixture.invoke(json!({})));
    let nodes = emitted_dependency_nodes(&response);
    println!(
        "default budget: {} emitted nodes; truncated={}",
        nodes.len(),
        response["truncated"]
    );
    assert!(
        nodes.len() <= 2000,
        "default node budget exceeded: {}",
        nodes.len()
    );
    assert_eq!(nodes.len(), 2000);
    assert_eq!(response["truncated"], true);
    assert_eq!(response["truncated_at_depth"], 1);
    assert_eq!(
        response["root"]["dependents"].as_array().unwrap().len(),
        1999
    );
    assert_eq!(nodes[1]["element"]["semantic_element_id"], "fn:near-0000");
    assert_eq!(
        nodes[1999]["element"]["semantic_element_id"],
        "fn:near-1998"
    );
    assert!(
        nodes
            .iter()
            .all(|node| node["element"]["semantic_element_id"] != "fn:far")
    );
    assert!(nodes.iter().all(|node| node["children_truncated"] == true));
    let _: lumvise_contracts::RelationshipTreeResponseV2 =
        serde_json::from_value(response).unwrap();
    let raised = success(fixture.invoke(json!({"max_nodes":5000})));
    assert_eq!(emitted_dependency_nodes(&raised).len(), 4005);
    assert!(raised.get("truncated").is_none());
    assert!(
        emitted_dependency_nodes(&raised)
            .iter()
            .any(|node| node["element"]["semantic_element_id"] == "fn:far")
    );
}

#[test]
fn dependency_tree_custom_budgets_count_repeats_and_allow_continuation() {
    let fixture = DependencyBudgetFixture::new(wide_dependency_fixture(4));
    let lower = success(fixture.invoke(json!({"max_nodes":6})));
    let nodes = emitted_dependency_nodes(&lower);
    assert_eq!(nodes.len(), 6);
    assert_eq!(lower["root"]["dependents"].as_array().unwrap().len(), 4);
    assert_eq!(nodes[5]["repeat_of"], "fn:root");
    assert_eq!(lower["truncated_at_depth"], 2);
    assert!(
        nodes[1..5]
            .iter()
            .all(|node| node["children_truncated"] == true)
    );
    let continued = success(fixture.invoke(json!({"semantic_element_id":"fn:near-0000"})));
    assert_eq!(
        continued["root"]["dependents"][0]["node"]["element"]["semantic_element_id"],
        "fn:far"
    );
    let raised = success(fixture.invoke(json!({"max_nodes":12})));
    assert_eq!(emitted_dependency_nodes(&raised).len(), 11);
    assert!(raised.get("truncated").is_none());
    assert!(raised.get("truncated_at_depth").is_none());
    assert!(
        emitted_dependency_nodes(&raised)
            .iter()
            .all(|node| node.get("children_truncated").is_none())
    );
    assert_eq!(success(fixture.invoke(json!({"max_nodes":11}))), raised);
}

#[test]
fn dependency_tree_depth_and_single_node_budgets_remain_independent() {
    let fixture = DependencyBudgetFixture::new(wide_dependency_fixture(4));
    let single = success(fixture.invoke(json!({"max_nodes":1})));
    assert_eq!(emitted_dependency_nodes(&single).len(), 1);
    assert_eq!(single["root"]["children_truncated"], true);
    assert_eq!(single["truncated_at_depth"], 1);
    let depth_limited = success(fixture.invoke(json!({"max_depth":1,"max_nodes":5})));
    assert_eq!(emitted_dependency_nodes(&depth_limited).len(), 5);
    assert!(depth_limited.get("truncated").is_none());
    let root_only = success(fixture.invoke(json!({"max_depth":0,"max_nodes":1})));
    assert_eq!(emitted_dependency_nodes(&root_only).len(), 1);
    assert!(root_only.get("truncated").is_none());
    assert!(root_only["root"].get("children_truncated").is_none());
}

#[test]
fn dependency_tree_validates_max_nodes_at_the_public_boundary() {
    let fixture = DependencyBudgetFixture::new(wide_dependency_fixture(1));
    for invalid in [json!(0), json!(20001), json!(-1), json!(1.5), json!("2")] {
        let error = fixture
            .runtime
            .invoke(
                PLUGIN_ID,
                DEPENDENCY_TREE_EXPORT_ID,
                json!({"semantic_element_id":"fn:root","max_nodes":invalid}),
            )
            .unwrap_err();
        let message = error.to_string();
        assert!(matches!(
            error,
            lumvise_plugin_runtime::PluginRuntimeError::SchemaValidation { .. }
        ));
        assert!(message.contains("/max_nodes"), "{invalid}: {message}");
        assert!(
            message.contains(&format!("offending value {invalid}")),
            "{message}"
        );
    }
    for valid in [json!(1), json!(20000), Value::Null] {
        success(fixture.invoke(json!({"max_nodes":valid})));
    }
}

#[test]
fn dependency_tree_small_graph_matches_the_existing_response() {
    let mut batch = wide_dependency_fixture(1);
    batch["semantic_elements"].as_array_mut().unwrap().remove(1);
    batch["semantic_relationships"]
        .as_array_mut()
        .unwrap()
        .pop();
    let fixture = DependencyBudgetFixture::new(batch);
    let mut response = success(fixture.invoke(json!({})));
    assert!(
        response
            .as_object_mut()
            .unwrap()
            .remove("commit_version")
            .unwrap()
            .is_i64()
    );
    assert!(
        response
            .as_object_mut()
            .unwrap()
            .remove("published_at")
            .unwrap()
            .is_string()
    );
    let root = json!({"semantic_element_id":"fn:root", "element_kind":"function", "name":"root",
        "path":"src/budget.rs", "parent_element_id":null, "start_line":null, "end_line":null});
    let caller = json!({"semantic_element_id":"fn:near-0000", "element_kind":"function", "name":"near-0000",
        "path":"src/budget.rs", "parent_element_id":null, "start_line":null, "end_line":null});
    let edge = json!({"source_element_id":"fn:near-0000", "target_element_id":"fn:root",
        "relationship_kind":"calls", "label":"calls", "target_label":null, "target_locator":null});
    assert_eq!(
        response,
        json!({"project_root":"/work/demo", "semantic_element_id":"fn:root",
        "direction":"dependents", "total_nodes":2, "max_depth":3,
        "root":{"element":root, "dependencies":[], "dependents":[{"relationship":edge,"cycle":false,
            "node":{"element":caller,"dependents":[],"dependencies":[{"relationship":edge,"cycle":true,
                "node":{"element":root,"repeat_of":"fn:root","dependencies":[],"dependents":[]}}]}}]}})
    );
}
