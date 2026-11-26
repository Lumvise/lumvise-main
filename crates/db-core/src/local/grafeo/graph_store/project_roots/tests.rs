use crate::local::grafeo::graph_rows::insert_element_node;
use crate::local::grafeo::graph_store::GraphPostCommit;
use crate::{
    DbError, LocalPersistence, SemanticElement, SemanticOperation, SemanticPersistence,
    SemanticResult,
};
use lumvise_resource_routing::InvocationControl;
use std::sync::atomic::Ordering;

#[test]
fn project_roots_reuses_same_revision_without_scanning_nodes() {
    let local = LocalPersistence::in_memory().unwrap();
    publish_roots(&local, "/repo", &["first", "second"]);
    assert_eq!(read_roots(&local), vec!["/repo"]);
    let scanned = scanned_nodes(&local);
    assert_eq!(scanned, 2, "the cold read must inspect the semantic nodes");

    assert_eq!(read_roots(&local), vec!["/repo"]);
    assert_eq!(
        scanned_nodes(&local),
        scanned,
        "a warm read must not scan nodes"
    );
}

#[test]
fn project_roots_publication_adds_a_new_root_to_a_warm_cache() {
    let local = LocalPersistence::in_memory().unwrap();
    publish_roots(&local, "/zeta", &["first", "second"]);
    assert_eq!(read_roots(&local), vec!["/zeta"]);

    publish_roots(&local, "/alpha", &["third"]);
    assert_eq!(read_roots(&local), vec!["/alpha", "/zeta"]);
}

#[test]
fn project_roots_publication_drops_only_the_last_active_element_root() {
    let local = LocalPersistence::in_memory().unwrap();
    publish_roots(&local, "/repo", &["first", "second"]);
    publish_roots(&local, "/retained", &["third"]);
    assert_eq!(read_roots(&local), vec!["/repo", "/retained"]);

    remove_element(&local, "first");
    assert_eq!(read_roots(&local), vec!["/repo", "/retained"]);
    remove_element(&local, "second");
    assert_eq!(read_roots(&local), vec!["/retained"]);
}

#[test]
fn project_roots_rolled_back_publication_rebuilds_without_the_aborted_root() {
    let local = LocalPersistence::in_memory().unwrap();
    publish_roots(&local, "/repo", &["retained"]);
    assert_eq!(read_roots(&local), vec!["/repo"]);
    let scanned = scanned_nodes(&local);
    abort_root_publication(&local);

    assert_eq!(read_roots(&local), vec!["/repo"]);
    assert!(
        scanned_nodes(&local) > scanned,
        "rollback must change the cache revision"
    );
    let rebuilt = scanned_nodes(&local);
    assert_eq!(read_roots(&local), vec!["/repo"]);
    assert_eq!(scanned_nodes(&local), rebuilt);
}

#[test]
fn project_roots_sql_failure_preserves_committed_graph_visibility() {
    let local = LocalPersistence::in_memory().unwrap();
    assert!(read_roots(&local).is_empty());
    fail_root_sql_publication(&local);

    assert_eq!(read_roots(&local), vec!["/unpublished"]);
    assert_eq!(read_roots(&local), vec!["/unpublished"]);
}

fn abort_root_publication(local: &LocalPersistence) {
    let storage = local.core.storage_manager().semantic_storage();
    let error = storage
        .commit_graph_write(|graph, version, _| {
            insert_element_node(graph, &root_element("/aborted", "aborted"), version)?;
            Err::<(), _>(DbError::Grafeo("forced roots rollback".into()))
        })
        .unwrap_err();
    assert!(error.to_string().contains("forced roots rollback"));
}

fn fail_root_sql_publication(local: &LocalPersistence) {
    let storage = local.core.storage_manager().semantic_storage();
    let outcome = storage
        .graph
        .write_semantic_through_post_commit(
            |graph| insert_element_node(graph, &root_element("/unpublished", "ahead"), 1),
            |_| Err::<(), _>(DbError::Grafeo("forced roots SQL failure".into())),
            |_| 1,
        )
        .unwrap();
    assert!(matches!(outcome, GraphPostCommit::Failed(_)));
}

fn read_roots(local: &LocalPersistence) -> Vec<String> {
    match local
        .execute(
            SemanticOperation::ProjectRoots,
            &InvocationControl::sixty_seconds(),
        )
        .unwrap()
    {
        SemanticResult::ProjectRoots(roots) => roots,
        result => panic!("expected ProjectRoots result, received {result:?}"),
    }
}

fn publish_roots(local: &LocalPersistence, root: &str, ids: &[&str]) {
    local
        .execute(
            SemanticOperation::SyncStructure {
                project_root: root.into(),
                elements: ids.iter().map(|id| root_element(root, id)).collect(),
                relationships: vec![],
            },
            &InvocationControl::sixty_seconds(),
        )
        .unwrap();
}

fn remove_element(local: &LocalPersistence, id: &str) {
    let result = local
        .execute(
            SemanticOperation::RemoveElement {
                semantic_element_id: id.into(),
            },
            &InvocationControl::sixty_seconds(),
        )
        .unwrap();
    assert!(matches!(result, SemanticResult::Removed { removed: true }));
}

fn scanned_nodes(local: &LocalPersistence) -> usize {
    local
        .core
        .graph
        .work
        .project_root_nodes_scanned
        .load(Ordering::Relaxed)
}

fn root_element(root: &str, id: &str) -> SemanticElement {
    SemanticElement {
        project_root: root.into(),
        semantic_element_id: id.into(),
        semantic_source_id: "roots-source".into(),
        path: format!("src/{id}.rs"),
        element_kind: "file".into(),
        name: id.into(),
        parent_element_id: None,
        content_fingerprint: None,
        start_line: None,
        end_line: None,
        lifecycle: "active".into(),
        revision_dependencies: vec![],
        match_evidence: None,
        metadata: serde_json::json!({}),
    }
}
