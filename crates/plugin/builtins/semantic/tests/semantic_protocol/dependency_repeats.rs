use super::*;
use serde_json::{Value, json};

#[test]
fn dependency_tree_expands_a_shared_element_once_across_three_paths() {
    let workspace = tempfile::tempdir().unwrap();
    let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[82; 32]));
    let broker = Arc::new(MemoryCapabilityBroker::default());
    let runtime = system(broker.clone());
    runtime.install(&installed).unwrap();
    runtime.start(PLUGIN_ID).unwrap();
    success(
        runtime
            .invoke(
                PLUGIN_ID,
                INGEST_EXPORT_ID,
                broker.observe_fixture(three_path_fixture()),
            )
            .unwrap(),
    );
    let response = success(
        runtime
            .invoke(
                PLUGIN_ID,
                DEPENDENCY_TREE_EXPORT_ID,
                json!({"semantic_element_id":"fn:root", "direction":"dependents"}),
            )
            .unwrap(),
    );
    runtime.stop(PLUGIN_ID).unwrap();
    assert_three_path_references(&response);
    let _: lumvise_contracts::RelationshipTreeResponseV2 =
        serde_json::from_value(response).unwrap();
}

fn three_path_fixture() -> Value {
    let mut batch = index_batch();
    let names = ["root", "path-a", "path-b", "path-c", "shared"]
        .into_iter()
        .map(str::to_owned)
        .chain((0..12).map(|index| format!("leaf-{index}-{}", "x".repeat(256))));
    batch["semantic_elements"] = names.map(|name| json!({
        "semantic_source_id":"source-main", "semantic_element_id":format!("fn:{name}"),
        "path":"src/paths.rs", "semantic_element_type":"function", "semantic_element_name":name
    })).collect();
    let paths = ["path-a", "path-b", "path-c"].into_iter().flat_map(|path| {
        [
            ("root".to_owned(), path.to_owned(), "contains"),
            ("shared".to_owned(), path.to_owned(), "calls"),
        ]
    });
    let leaves = (0..12).map(|index| {
        (
            format!("leaf-{index}-{}", "x".repeat(256)),
            "shared".to_owned(),
            "calls",
        )
    });
    batch["semantic_relationships"] = paths.chain(leaves).map(|(source, target, kind)| json!({
        "source_element_id":format!("fn:{source}"), "target_element_id":format!("fn:{target}"),
        "relationship_kind":kind, "relationship_label":kind
    })).collect();
    batch
}

fn assert_three_path_references(response: &Value) {
    let branches: Vec<_> = response["root"]["dependents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|branch| branch["node"]["element"]["semantic_element_id"] == "fn:shared")
        .collect();
    assert_eq!(branches.len(), 3);
    let shared: Vec<_> = branches.iter().map(|branch| &branch["node"]).collect();
    let response_bytes = serde_json::to_vec(response).unwrap().len();
    println!("three-path response: {response_bytes} bytes");
    assert_eq!(
        shared
            .iter()
            .filter(|node| node["repeat_of"].is_null())
            .count(),
        1
    );
    assert_eq!(shared[0]["dependents"].as_array().unwrap().len(), 12);
    let targets: std::collections::BTreeSet<_> = branches
        .iter()
        .map(|branch| {
            assert_eq!(branch["relationship"]["source_element_id"], "fn:shared");
            branch["relationship"]["target_element_id"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        targets,
        std::collections::BTreeSet::from(["fn:path-a", "fn:path-b", "fn:path-c"])
    );
    assert_empty_references(&shared[1..]);
    let expanded_bytes = serde_json::to_vec(shared[0]).unwrap().len();
    assert!(
        response_bytes < expanded_bytes * 2,
        "expected less than two copies of the shared subtree: {response_bytes} vs {expanded_bytes}"
    );
    println!("one shared subtree: {expanded_bytes} bytes; response smaller than two copies");
}

fn assert_empty_references(nodes: &[&Value]) {
    for node in nodes {
        assert_eq!(node["repeat_of"], "fn:shared");
        assert_eq!(node["dependencies"], json!([]));
        assert_eq!(node["dependents"], json!([]));
    }
}
