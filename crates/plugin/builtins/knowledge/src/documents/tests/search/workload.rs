//! Retrieval work bounds across projects and across a revoked grant, on one long-lived plugin.
use super::*;
use lumvise_contracts::{KnowledgeProjectGrant, KnowledgeProjectIdentity, KnowledgeSpaceKind};
use std::time::Instant;

const PROJECTS: [&str; 3] = ["/p0", "/p1", "/p2"];
const DOCUMENTS: usize = 2_000;

impl SearchWorkspace {
    /// Copies a real fixture write under a new identity, so the corpus grows without reseeding
    /// persistence for every document. The copy is a valid locator, body and active-root pair.
    fn replicate(&mut self, template: &Value, id: &str, title: &str, content: &str) {
        let template_id = template["semantic_element_id"].as_str().unwrap();
        let mut element = self.graph.elements[template_id].clone();
        let locator = &mut element["metadata"]["indexer_metadata"]["knowledge_document"];
        let template_body = locator["artifact_id"].as_str().unwrap().to_owned();
        let element_id = format!("{template_id}:{id}");
        let body_id = format!("{template_body}:{id}");
        locator["artifact_id"] = json!(body_id);
        locator["document_id"] = json!(id);
        element["semantic_element_id"] = json!(element_id);
        element["metadata"]["producer_element_id"] = json!(element_id);
        element["path"] = json!(crate::documents::record_format::storage_path(id));
        element["name"] = json!(title);
        element["revision_dependencies"][0]["record_id"] = json!(body_id);
        let mut body = self.graph.artifacts[&template_body].clone();
        body["artifact_id"] = json!(body_id);
        body["title"] = json!(title);
        body["content"] = json!(content);
        body["searchable_text"] = json!(content);
        body["metadata"]["knowledge_document"]["document_id"] = json!(id);
        body["metadata"]["knowledge_document"]["title"] = json!(title);
        self.graph.elements.insert(element_id, element);
        self.graph.artifacts.insert(body_id, body);
    }

    fn requested_bodies(&self) -> usize {
        self.graph.targeted_reads.len()
    }
}

fn ids(found: &Value, field: &str) -> Vec<String> {
    found[field]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["document_id"].as_str().unwrap().to_owned())
        .collect()
}

/// Run with `--include-ignored --nocapture` to see wall time; the assertions bound work, not time.
#[test]
#[ignore = "repeatable 3-project, 2,000-document retrieval workload"]
fn three_projects_with_two_thousand_documents_embed_once_and_read_only_returned_bodies() {
    let mut workspace = SearchWorkspace::default();
    workspace.graph.embeddings.enabled = true;
    let templates = PROJECTS
        .iter()
        .map(|root| workspace.create(root, "template", "Template", "Unrelated filler"))
        .collect::<Vec<_>>();
    for index in 0..DOCUMENTS - PROJECTS.len() {
        let (title, content) = match index {
            1234 => ("Connections".to_owned(), "Unrelated filler".to_owned()),
            7 | 500 | 1500 => (format!("Note {index}"), "pipeline notes".to_owned()),
            1000 => (format!("Note {index}"), "secondary notes".to_owned()),
            _ => (format!("Note {index}"), "Unrelated filler".to_owned()),
        };
        workspace.replicate(
            &templates[index % PROJECTS.len()],
            &format!("doc-{index:04}"),
            &title,
            &content,
        );
    }
    let embedded = |workspace: &SearchWorkspace| {
        (
            workspace.graph.embeddings.queries,
            workspace.graph.embeddings.documents,
        )
    };

    let started = Instant::now();
    let cold = workspace.search("search_documents", json!({"query":"connections"}));
    let cold_time = started.elapsed();
    let (queries, documents) = embedded(&workspace);
    // The exact title leads, then equal scores by document id, then the weaker related hit.
    let expected = ["doc-1234", "doc-0007", "doc-0500", "doc-1500", "doc-1000"];
    assert_eq!(ids(&cold, "documents"), expected);
    let scores = cold["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["score"].as_f64().unwrap())
        .collect::<Vec<_>>();
    assert!(scores[..4].iter().all(|score| *score == 1.0));
    assert!((scores[4] - 0.8).abs() < 0.00001);
    assert_eq!(queries, 1);
    assert_eq!(documents, DOCUMENTS);
    assert_eq!(
        workspace.bodies_read(),
        DOCUMENTS,
        "a cold search reads each body once"
    );
    assert!(
        workspace.requested_bodies()
            <= DOCUMENTS / crate::search::EMBED_BATCH_SIZE + PROJECTS.len(),
        "cold bodies are read in batches, not one request per document"
    );

    let started = Instant::now();
    let warm = workspace.search("search_documents", json!({"query":"connections"}));
    let warm_time = started.elapsed();
    assert_eq!(warm, cold, "warm results equal cold results");
    assert_eq!(embedded(&workspace), (queries + 1, documents));
    assert_eq!(workspace.bodies_read(), expected.len());
    assert_eq!(
        workspace.requested_bodies(),
        1,
        "returned bodies are read together"
    );

    let started = Instant::now();
    let combined = workspace.search("search_knowledge", json!({"query":"connections","limit":3}));
    let combined_time = started.elapsed();
    assert_eq!(
        ids(&combined, "results"),
        ["doc-1234", "doc-0007", "doc-0500"]
    );
    assert_eq!(embedded(&workspace), (queries + 2, documents));
    assert_eq!(
        workspace.bodies_read(),
        0,
        "combined search returns metadata only"
    );
    println!("cold {cold_time:?}, warm {warm_time:?}, combined warm {combined_time:?}");
}

#[test]
fn a_revoked_project_grant_removes_a_warm_document_from_both_searches() {
    let mut workspace = SearchWorkspace::default();
    workspace.graph.embeddings.enabled = true;
    let root = "assistant-space://profile";
    let mut scope = spaces::fixture_scope(root, KnowledgeSpaceKind::Assistant);
    workspace.graph.memory_scope = Some(scope.clone());
    workspace.create(root, "preferences", "Preferences", "pipeline");
    let project = KnowledgeProjectIdentity {
        project_id: "project-a".into(),
        project_root: "/source".into(),
        storage_authority: "fixture-store".into(),
    };
    scope.project_grants.push(KnowledgeProjectGrant {
        project: project.clone(),
        writable: false,
    });
    scope.source_projects.push(project);
    workspace.graph.memory_scope = Some(scope.clone());
    workspace.create(root, "decision", "Decision", "pipeline");
    let request = json!({"query":"connections","project_root":root});
    for _ in 0..2 {
        let found = workspace.search("search_documents", request.clone());
        assert_eq!(ids(&found, "documents"), ["decision", "preferences"]);
    }

    scope.project_grants.clear();
    workspace.graph.memory_scope = Some(scope);
    let found = workspace.search("search_documents", request.clone());
    assert_eq!(ids(&found, "documents"), ["preferences"]);
    assert_eq!(workspace.bodies_read(), 1, "the revoked body is never read");
    let combined = workspace.search("search_knowledge", request);
    assert_eq!(ids(&combined, "results"), ["preferences"]);
    assert_eq!(workspace.bodies_read(), 0);
}
