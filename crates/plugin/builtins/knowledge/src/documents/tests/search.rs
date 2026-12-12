//! Exercise both public searches with the same long-lived plugin and instrumented host.
use super::*;
use crate::KnowledgePlugin;
use lumvise_plugin_sdk::PluginApplication;

#[derive(Default)]
struct SearchWorkspace {
    graph: FakeDocumentGraph,
    plugin: KnowledgePlugin,
}

impl SearchWorkspace {
    fn create(&mut self, root: &str, id: &str, title: &str, content: &str) -> Value {
        let request = json!({"document_id":id, "document_kind":"report",
            "project_root":root,"title":title,"content":content});
        self.graph.call("create_document", request).unwrap()["document"].take()
    }

    fn search(&mut self, export: &str, request: Value) -> Value {
        self.graph.targeted_reads.clear();
        let mut context = PluginContext::for_test(&mut self.graph);
        self.plugin.dispatch(export, request, &mut context).unwrap()
    }

    fn bodies_read(&self) -> usize {
        self.graph
            .targeted_reads
            .iter()
            .filter_map(|read| read["artifact_ids"].as_array())
            .map(Vec::len)
            .sum()
    }
}

#[test]
fn same_id_in_two_projects_keeps_each_score() {
    let mut workspace = SearchWorkspace::default();
    workspace.graph.embeddings.enabled = true;
    workspace.create("/a", "overview", "A", "pipeline");
    workspace.create("/b", "overview", "B", "secondary");
    for (export, field) in [
        ("search_knowledge", "results"),
        ("search_documents", "documents"),
        ("document.search", "documents"),
    ] {
        let found = workspace.search(export, json!({"query":"connections"}));
        let hits = found[field].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0]["project_root"], "/a");
        assert_eq!(hits[0]["score"], 1.0);
        assert_eq!(hits[1]["project_root"], "/b");
        assert!((hits[1]["score"].as_f64().unwrap() - 0.8).abs() < 0.00001);
    }
}

#[test]
fn exact_title_survives_an_orthogonal_embedding_and_the_combined_threshold() {
    let mut workspace = SearchWorkspace::default();
    workspace.graph.embeddings.enabled = true;
    workspace.create("/a", "decision", "ADR 0002", "pipeline");
    let found = workspace.search("search_knowledge", json!({"query":"adr 0002"}));
    assert_eq!(found["results"][0]["document_id"], "decision");
}

#[test]
fn mentions_cannot_crowd_out_an_exact_title_before_truncation() {
    let mut workspace = SearchWorkspace::default();
    workspace.create("/a", "z-decision", "ADR 0002", "pipeline");
    for index in 0..10 {
        workspace.create("/a", &format!("note-{index}"), "Notes", "See ADR 0002");
    }
    for enabled in [true, false] {
        workspace.graph.embeddings.enabled = enabled;
        let docs = workspace.search("search_documents", json!({"query":"ADR 0002"}));
        assert_eq!(docs["documents"][0]["document_id"], "z-decision");
        let hits = workspace.search("search_knowledge", json!({"query":"ADR 0002", "limit":1}));
        assert_eq!(hits["results"][0]["document_id"], "z-decision");
    }
}

#[test]
fn warm_search_embeds_one_question_and_reads_only_returned_or_changed_bodies() {
    let mut workspace = SearchWorkspace::default();
    workspace.graph.embeddings.enabled = true;
    let original = workspace.create("/a", "first", "First", "pipeline");
    for index in 1..25 {
        workspace.create("/a", &format!("note-{index}"), "Notes", "pipeline");
    }
    let request = json!({"query":"connections","limit":1});
    workspace.search("search_knowledge", request.clone());
    let queries = workspace.graph.embeddings.queries;
    let result = workspace.search("search_knowledge", request);
    assert_eq!(result["results"][0]["document_id"], "first");
    assert_eq!(workspace.graph.embeddings.queries - queries, 1);
    assert_eq!(
        workspace.bodies_read(),
        0,
        "combined hits only return metadata"
    );
    let docs = workspace.search("search_documents", json!({"query":"connections"}));
    assert_eq!(docs["documents"].as_array().unwrap().len(), 10);
    assert_eq!(workspace.bodies_read(), 10);
    workspace
        .graph
        .call(
            "update_document",
            revision_request(&original, json!({"title":"Änderung","content":"new text"})),
        )
        .unwrap();
    let changed = workspace.search("search_knowledge", json!({"query":"änderung","limit":1}));
    assert_eq!(changed["results"][0]["title"], "Änderung");
    assert_eq!(workspace.bodies_read(), 1);
    assert_eq!(workspace.graph.embeddings.documents, 26);
}

#[path = "search/workload.rs"]
mod workload;
