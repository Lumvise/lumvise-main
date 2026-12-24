//! External-user regressions exercise the packaged Knowledge protocol and native storage.
use super::*;
use serde_json::{Value, json};

#[derive(Default)]
struct KnowledgeRegressionBroker {
    storage: MemoryStorageBroker,
    commits_to_move: Mutex<usize>,
    fenced_commits: Mutex<Vec<i64>>,
    fail_embeddings: bool,
    fail_family_read: bool,
    embedding_engine: Mutex<Option<&'static str>>,
    embedding_model: Mutex<Option<&'static str>>,
    /// A second vector space of the same size: scores within it match, scores across the two do not.
    swap_embedding_axes: Mutex<bool>,
    /// Switches to that other space, as model `switched`, after this many document embeddings.
    document_embeddings_until_switch: Mutex<Option<usize>>,
}

impl HostCapabilityBroker for KnowledgeRegressionBroker {
    fn invoke(&self, request: HostCapabilityRequest) -> Result<Value, HostCapabilityError> {
        if request.capability_id == "neural.embed" {
            if self.fail_embeddings {
                return Err(host_error("neural.embed", "host_capability_unavailable"));
            }
            if request.input["task"] == "document" {
                self.switch_model_when_due();
            }
            let mut reply = regression_embeddings(&request.input);
            reply["engine_id"] = json!(*self.embedding_engine.lock().unwrap());
            reply["model"] = json!(*self.embedding_model.lock().unwrap());
            if *self.swap_embedding_axes.lock().unwrap() {
                for vector in reply["vectors"].as_array_mut().unwrap() {
                    vector.as_array_mut().unwrap().reverse();
                }
            }
            return Ok(reply);
        }
        if request.capability_id == "storage.semantic"
            && request.input["operation"] == "revision_families"
            && let Some(commit) = request.input["query"]["expected_commit_version"].as_i64()
        {
            self.advance_during_read(commit);
            if self.fail_family_read {
                return Err(HostCapabilityError::new(
                    "storage.semantic",
                    "host_capability_execution_failed",
                    "storage.semantic operation failed: invalid value bad; expected a valid family query",
                    false,
                ));
            }
        }
        self.storage.invoke(request)
    }
}

impl KnowledgeRegressionBroker {
    fn switch_model_when_due(&self) {
        let mut until_switch = self.document_embeddings_until_switch.lock().unwrap();
        *until_switch = match *until_switch {
            Some(0) => {
                *self.embedding_model.lock().unwrap() = Some("switched");
                *self.swap_embedding_axes.lock().unwrap() = true;
                None
            }
            remaining => remaining.map(|count| count - 1),
        };
    }

    fn advance_during_read(&self, commit: i64) {
        self.fenced_commits.lock().unwrap().push(commit);
        let mut remaining = self.commits_to_move.lock().unwrap();
        if *remaining == 0 {
            return;
        }
        *remaining -= 1;
        let element = test_element(&format!("concurrent-{commit}"), "/work/demo");
        self.storage.add_source_after_publication(element);
    }
}

fn regression_embeddings(input: &Value) -> Value {
    let vectors = input["texts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|text| {
            if input["task"] == "query" {
                return vec![1.0_f32, 0.0];
            }
            match text.as_str().unwrap() {
                text if text.contains("FRAMES report") => vec![0.8, 0.6],
                text if text.contains("Reference context") => vec![0.6, 0.8],
                text if text.contains("Coverage specification") => vec![0.7, 0.71414286],
                _ => vec![0.53, 0.84799767],
            }
        })
        .collect::<Vec<_>>();
    json!({"vectors":vectors})
}

fn seed_search_documents(system: &PluginSystem) {
    for (id, kind, title) in [
        ("frames-report", "report", "FRAMES report"),
        ("frames-context", "context", "Reference context"),
        ("unrelated-report", "report", "Invoice report"),
    ] {
        invoke_value(
            system,
            "create_document",
            json!({
                "project_root":"/work/demo", "document_id":id, "document_kind":kind,
                "title":title, "content":"Nomic retrieval measurements and recall observations."
            }),
        );
    }
}

#[test]
fn user_search_keeps_lexical_document_fallback_and_applies_the_combined_limit() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker {
        fail_embeddings: true,
        ..Default::default()
    });
    broker.storage.put_knowledge(
        "literal-note",
        "file:retrieval",
        "FRAMES report observations",
    );
    let system = regression_system(&workspace, broker);
    seed_search_documents(&system);
    let reply = invoke_value(
        &system,
        SEARCH_EXPORT_ID,
        json!({
            "project_root":"/work/demo", "query":"FRAMES report", "limit":1
        }),
    );
    assert_eq!(reply["mode"], "lexical");
    assert_eq!(reply["results"].as_array().unwrap().len(), 1);
    assert_eq!(reply["results"][0]["document_id"], "frames-report");
}

fn regression_system(
    workspace: &tempfile::TempDir,
    broker: Arc<KnowledgeRegressionBroker>,
) -> PluginSystem {
    let system = start_packaged_knowledge(workspace, broker);
    let semantic = signed_semantic_fixture(workspace.path(), &SigningKey::from_bytes(&[43; 32]));
    system.install(&semantic).unwrap();
    system.start("builtin.semantic").unwrap();
    system
}

#[test]
fn user_search_merges_reports_context_and_artifacts_and_drops_unrelated_hits() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker::default());
    broker
        .storage
        .put_knowledge("unrelated", "file:billing", "Invoice requirements");
    broker
        .storage
        .put_knowledge("coverage", "file:search", "Coverage specification");
    let system = regression_system(&workspace, broker);
    seed_search_documents(&system);
    let reply = invoke_value(
        &system,
        SEARCH_EXPORT_ID,
        json!({
            "project_root":"/work/demo", "query":"Nomic FRAMES retrieval recall"
        }),
    );
    let identities = reply["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["kind"].clone(),
                hit["document_id"]
                    .as_str()
                    .or(hit["artifact_id"].as_str())
                    .unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        identities,
        [
            (json!("document"), "frames-report"),
            (json!("artifact"), "coverage"),
            (json!("document"), "frames-context")
        ]
    );
}

#[test]
fn a_minilm_score_that_other_models_give_unrelated_notes_is_a_hit() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker {
        embedding_model: Mutex::new(Some("all-minilm-l6-v2")),
        ..Default::default()
    });
    broker
        .storage
        .put_knowledge("invoices", "file:billing", "Invoice requirements");
    let system = regression_system(&workspace, broker);
    let request = json!({"project_root":"/work/demo", "query":"Which bills are open?"});
    let reply = invoke_value(&system, SEARCH_EXPORT_ID, request);
    assert_eq!(reply["results"][0]["artifact_id"], "invoices");
}

#[test]
fn stored_vectors_are_not_compared_with_a_query_from_another_engine_or_model() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker::default());
    broker
        .storage
        .put_knowledge("unrelated", "file:billing", "Invoice requirements");
    broker
        .storage
        .put_knowledge("coverage", "file:search", "Coverage specification");
    let system = regression_system(&workspace, broker.clone());
    seed_search_documents(&system);
    let search = || {
        invoke_value(
            &system,
            SEARCH_EXPORT_ID,
            json!({"project_root":"/work/demo", "query":"Nomic FRAMES retrieval recall"}),
        )
    };
    let vectors_written = || {
        broker
            .storage
            .vector_write_sizes
            .lock()
            .unwrap()
            .iter()
            .sum::<usize>()
    };
    let expected = search();
    assert_eq!(expected["results"].as_array().unwrap().len(), 3);
    for (engine, model, swapped) in [
        ("fastembed", "model-a", true),
        ("fastembed", "model-b", false),
        ("fastembed::bge-cls-v1", "model-b", true),
    ] {
        *broker.embedding_engine.lock().unwrap() = Some(engine);
        *broker.embedding_model.lock().unwrap() = Some(model);
        *broker.swap_embedding_axes.lock().unwrap() = swapped;
        assert_eq!(search(), expected, "{engine} {model}");
        let written = vectors_written();
        assert_eq!(search(), expected, "{engine} {model}");
        assert_eq!(
            vectors_written(),
            written,
            "a repeated search embeds nothing"
        );
    }
    invoke_value(
        &system,
        REBUILD_EXPORT_ID,
        json!({"project_root":"/work/demo"}),
    );
    let written = vectors_written();
    assert_eq!(search(), expected);
    assert_eq!(vectors_written(), written, "search reuses rebuilt vectors");
}

#[test]
fn a_model_switch_during_a_search_or_rebuild_never_mixes_two_vector_spaces() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker::default());
    let long_title = format!("Coverage specification {}", "x".repeat(300 * 1024));
    for (id, title) in [
        ("unrelated", "Invoice requirements"),
        ("coverage", long_title.as_str()),
    ] {
        broker.storage.put_knowledge(id, "file:search", title);
    }
    let system = regression_system(&workspace, broker.clone());
    // The query is embedded by the old model, every note by the new one.
    *broker.document_embeddings_until_switch.lock().unwrap() = Some(0);
    let reply = invoke_value(
        &system,
        SEARCH_EXPORT_ID,
        json!({"project_root":"/work/demo", "query":"Nomic recall"}),
    );
    assert_eq!(reply["mode"], "lexical");
    assert!(reply["results"].as_array().unwrap().is_empty());

    // The long note needs two requests; the switch happens between them.
    *broker.embedding_model.lock().unwrap() = None;
    *broker.swap_embedding_axes.lock().unwrap() = false;
    *broker.document_embeddings_until_switch.lock().unwrap() = Some(1);
    let reply = system
        .invoke(
            PLUGIN_ID,
            REBUILD_EXPORT_ID,
            json!({"project_root":"/work/demo"}),
        )
        .unwrap();
    assert!(
        matches!(reply, WireOutcome::Failed { ref error } if error.retryable && error.code == "embedding_model_changed"),
        "{reply:?}"
    );
    assert!(broker.storage.vector_write_sizes.lock().unwrap().is_empty());
}

fn seed_read_source(broker: &MemoryStorageBroker) {
    let mut element = test_element(
        "filesystem:fixture:src/search.rs:function:search:",
        "/work/demo",
    );
    element.path = "src/search.rs".into();
    index_source(broker, &element);
}

fn index_source(broker: &MemoryStorageBroker, element: &SemanticElement) -> Value {
    let mut source = json!(element);
    source["semantic_element_type"] = json!(element.element_kind);
    source["semantic_element_name"] = json!(element.name);
    let batch = semantic_seed::observe_fresh_source_input(
        broker.persistence.as_ref(),
        json!({
            "project_root":element.project_root, "provider_instance_id":"filesystem-fixture",
            "semantic_sources":[{"semantic_source_id":element.semantic_source_id, "kind":"repository",
                "name":"Sources", "root_path":element.project_root, "root_uri":format!("file://{}", element.project_root)}],
            "replace_paths":[element.path], "semantic_elements":[source],
            "semantic_relationships":[], "semantic_artifacts":[], "removed_paths":[],
            "removed_artifact_ids":[], "replace_existing":true
        }),
    );
    documents::ingest(broker, batch).unwrap()["output"].clone()
}

fn debug_read(system: &PluginSystem) -> WireOutcome {
    system.invoke(PLUGIN_ID, DEBUG_C4_EXPORT_ID, json!({
        "project_root":"/work/demo", "target_id":"filesystem:fixture:src/search.rs:function:search:"
    })).unwrap()
}

#[test]
fn user_read_reloads_its_snapshot_when_an_index_commit_moves_once() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker::default());
    seed_read_source(&broker.storage);
    *broker.commits_to_move.lock().unwrap() = 1;
    let system = regression_system(&workspace, broker.clone());
    let reply = debug_read(&system);
    assert!(
        matches!(reply, WireOutcome::Succeeded { ref value } if value["status"] == "ok"),
        "{reply:?}"
    );
    let commits = broker.fenced_commits.lock().unwrap();
    assert_eq!(commits.len(), 2, "one new view after the interrupted read");
    assert!(
        commits[1] > commits[0],
        "the retry must recapture, not reuse the stale fence"
    );
}

#[test]
fn user_read_exhaustion_is_bounded_and_retryable() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker::default());
    seed_read_source(&broker.storage);
    *broker.commits_to_move.lock().unwrap() = 10;
    let system = regression_system(&workspace, broker.clone());
    let reply = debug_read(&system);
    assert!(
        matches!(reply, WireOutcome::Failed { ref error } if error.retryable && error.message.contains("captured read commit")),
        "{reply:?}"
    );
    assert_eq!(
        broker.fenced_commits.lock().unwrap().len(),
        4,
        "initial read plus three retries"
    );
}

#[test]
fn user_read_does_not_retry_other_storage_errors() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker {
        fail_family_read: true,
        ..Default::default()
    });
    seed_read_source(&broker.storage);
    let system = regression_system(&workspace, broker.clone());
    let reply = debug_read(&system);
    assert!(
        matches!(reply, WireOutcome::Failed { ref error } if !error.retryable && error.message.ends_with("expected a valid family query")),
        "{reply:?}"
    );
    assert_eq!(broker.fenced_commits.lock().unwrap().len(), 1);
}

#[test]
fn user_source_refresh_reloads_its_captured_read_before_publishing() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker::default());
    seed_read_source(&broker.storage);
    let system = regression_system(&workspace, broker.clone());
    let id = "filesystem:fixture:src/search.rs:function:search:";
    invoke_value(
        &system,
        "create_document",
        json!({"project_root":"/work/demo",
        "document_id":"source-report", "document_kind":"report", "title":"Source report", "content":"Keep authored report",
        "tags":["scoped-c4"], "references":[{"target_kind":"semantic_element", "semantic_element_id":id}],
        "metadata":{"nucleus":{"target_element_id":id}}}),
    );
    *broker.commits_to_move.lock().unwrap() = 1;
    let reply = invoke_value(
        &system,
        ELEMENT_TRIGGER_EXPORT_ID,
        json!({
        "project_root":"/work/demo", "base_revision":0, "target_revision":1,
        "changed":[{"entity_id":id, "entity_kind":"semantic_element", "disposition":"upserted"}]}),
    );
    assert_eq!(reply["acknowledged"], true);
    let commits = broker.fenced_commits.lock().unwrap();
    assert_eq!(commits.len(), 2);
    assert!(commits[1] > commits[0]);
}

#[test]
fn user_stable_id_returns_new_lines_after_edited_file_is_reindexed() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(KnowledgeRegressionBroker::default());
    let path = workspace.path().join("search.rs");
    let id = "filesystem:fixture:search.rs:function:search:";
    let root = workspace.path().to_str().unwrap();
    let mut element = test_element(id, root);
    element.path = "search.rs".into();
    element.start_line = Some(1);
    element.end_line = Some(3);
    std::fs::write(&path, "fn search() {\n    first();\n}\n").unwrap();
    index_source(&broker.storage, &element);
    let system = regression_system(&workspace, broker.clone());
    assert_eq!(
        invoke_value(
            &system,
            GET_ELEMENT_EXPORT_ID,
            json!({"semantic_element_id":id})
        )["element"]["start_line"],
        1
    );
    std::fs::write(
        &path,
        "// Added heading\n\nfn search() {\n    second();\n    third();\n}\n",
    )
    .unwrap();
    element.start_line = Some(3);
    element.end_line = Some(6);
    index_source(&broker.storage, &element);
    let reply = invoke_value(
        &system,
        GET_ELEMENT_EXPORT_ID,
        json!({"semantic_element_id":id}),
    );
    assert_eq!(
        (
            reply["element"]["start_line"].as_i64(),
            reply["element"]["end_line"].as_i64()
        ),
        (Some(3), Some(6))
    );
    assert_ne!(reply["element"]["semantic_element_id"], id);
    let exact_id = reply["element"]["semantic_element_id"].clone();
    element.start_line = Some(10);
    element.end_line = Some(12);
    std::fs::write(
        &path,
        format!("{}fn search() {{\n    fourth();\n}}\n", "\n".repeat(9)),
    )
    .unwrap();
    index_source(&broker.storage, &element);
    let exact = invoke_value(
        &system,
        GET_ELEMENT_EXPORT_ID,
        json!({"semantic_element_id":exact_id}),
    );
    assert_eq!(
        (
            exact["element"]["start_line"].as_i64(),
            exact["element"]["end_line"].as_i64()
        ),
        (Some(3), Some(6))
    );
    let current = invoke_value(
        &system,
        GET_ELEMENT_EXPORT_ID,
        json!({"semantic_element_id":id}),
    );
    assert_eq!(
        (
            current["element"]["start_line"].as_i64(),
            current["element"]["end_line"].as_i64()
        ),
        (Some(10), Some(12))
    );
}
