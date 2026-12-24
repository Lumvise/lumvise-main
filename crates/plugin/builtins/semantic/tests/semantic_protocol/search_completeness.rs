//! Searches must not lose hits to a candidate limit or a missing project scope.
use super::{success, support};
use ed25519_dalek::SigningKey;
use lumvise_db_core::{
    ArtifactTextVector, SemanticElement, SemanticOperation, SemanticPersistence,
    StoredSemanticElementTextVector,
};
use lumvise_plugin_runtime::PluginSystem;
use lumvise_plugin_semantic::{PLUGIN_ID, SEARCH_EXPORT_ID};
use lumvise_resource_routing::InvocationControl;
use serde_json::{Value, json};
use std::sync::Arc;
use support::{ControlledTestInvoke, MemoryCapabilityBroker, signed_install, system};

struct SearchFixture {
    runtime: PluginSystem,
    broker: Arc<MemoryCapabilityBroker>,
    _workspace: tempfile::TempDir,
}

impl SearchFixture {
    fn new() -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[76; 32]));
        let broker = Arc::new(MemoryCapabilityBroker::default());
        let runtime = system(Arc::clone(&broker));
        runtime.install(&installed).unwrap();
        runtime.start(PLUGIN_ID).unwrap();
        Self {
            runtime,
            broker,
            _workspace: workspace,
        }
    }

    fn embed_available(&self, available: bool) {
        *self.broker.embed_available.lock().unwrap() = available;
    }

    /// Stores elements with their content vectors, as the indexer and the vector hook do.
    fn store(&self, root: &str, elements: Vec<(SemanticElement, [f32; 4])>) {
        let persistence = self.broker.persistence();
        let vectors = elements
            .iter()
            .map(|(element, vector)| StoredSemanticElementTextVector {
                semantic_element_id: element.semantic_element_id.clone(),
                project_root: root.into(),
                content_fingerprint: element.content_fingerprint.clone().unwrap(),
                chunk: 0,
                vector: ArtifactTextVector {
                    engine_id: "test-fixture-embed".into(),
                    model: Some("test-model".into()),
                    dimensions: 4,
                    vector: vector.to_vec(),
                    normalized: false,
                    metadata: json!({}),
                },
            })
            .collect();
        let elements = elements.into_iter().map(|(element, _)| element).collect();
        support::sync_elements(&persistence, root, elements);
        SemanticPersistence::execute(
            persistence.as_ref(),
            SemanticOperation::StoreElementTextVectors {
                project_root: root.into(),
                vectors,
            },
            &InvocationControl::sixty_seconds(),
        )
        .unwrap();
    }

    fn search(&self, request: Value) -> Value {
        success(
            self.runtime
                .invoke(PLUGIN_ID, SEARCH_EXPORT_ID, request)
                .unwrap(),
        )
    }
}

impl Drop for SearchFixture {
    fn drop(&mut self) {
        self.runtime.stop(PLUGIN_ID).unwrap();
    }
}

fn result_ids(response: &Value) -> Vec<&str> {
    let results = response["results"].as_array().unwrap().iter();
    results
        .map(|result| result["element"]["semantic_element_id"].as_str().unwrap())
        .collect()
}

#[test]
fn a_rare_kind_is_found_behind_more_matches_than_the_first_candidate_page_holds() {
    let fixture = SearchFixture::new();
    // The first page for a kind search holds 1,280 candidates. The fake embedding of a query with
    // `semantic` is [0, 0, 0, 1], so every function is closer to it than the class.
    let mut elements = (0..1_300)
        .map(|number| {
            let id = format!("a_parser_{number:04}");
            let function = support::element("/work/demo", &id, "function");
            (function, [0.0, 0.0, 0.0, 1.0])
        })
        .collect::<Vec<_>>();
    let class = support::element("/work/demo", "z_parser_rare", "class");
    elements.push((class, [0.0, 0.0, 1.0, 1.0]));
    fixture.store("/work/demo", elements);
    let search = |query: &str| {
        fixture
            .search(json!({"query": query, "project_root": "/work/demo", "element_kind": "class"}))
    };

    let by_name = search("parser");
    assert_eq!(by_name["mode"], "lexical_fallback");
    assert_eq!(result_ids(&by_name), ["z_parser_rare"]);

    fixture.embed_available(true);
    let by_content = search("semantically");
    assert_eq!(by_content["mode"], "vector");
    assert_eq!(by_content["candidate_count"], 0, "no name matches");
    assert_eq!(result_ids(&by_content), ["z_parser_rare"]);

    let unscoped = json!({"query": "semantically", "element_kind": "class"});
    assert_eq!(
        result_ids(&fixture.search(unscoped.clone())),
        ["z_parser_rare"]
    );

    // The larger read of every project could take longer than one call may.
    let other = support::element("/work/other", "other", "function");
    fixture.store("/work/other", vec![(other, [0.0, 0.0, 0.0, 1.0])]);
    fixture.broker.reset_semantic_operation_counts();
    fixture.search(unscoped);
    let reads = fixture
        .broker
        .semantic_operation_count("search_element_candidates");
    assert_eq!(reads, 1);
}

#[test]
fn an_unscoped_search_compares_the_content_of_every_project() {
    let fixture = SearchFixture::new();
    for (root, id, vector) in [
        ("/work/a", "first", [1.0, 0.0, 0.0, 1.0]),
        ("/work/b", "second", [0.0, 0.0, 0.0, 1.0]),
    ] {
        let element = support::element(root, id, "function");
        fixture.store(root, vec![(element, vector)]);
    }
    fixture.embed_available(true);
    let by_content = fixture.search(json!({"query": "semantically"}));
    assert_eq!(by_content["mode"], "vector");
    assert_eq!(result_ids(&by_content), ["second", "first"]);

    // A name match in one project must not hide the content of the other.
    let by_name_and_content = fixture.search(json!({"query": "semantically first"}));
    assert!(result_ids(&by_name_and_content).contains(&"second"));
}
