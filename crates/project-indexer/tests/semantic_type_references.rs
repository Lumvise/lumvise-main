use lumvise_contracts::IndexBatchRequest;
use lumvise_project_indexer::{
    FilesystemProjectSource, ProjectIndexer, ScanScope, SemanticIndexProjection,
    TreeSitterProjectParser,
};
use std::{collections::BTreeSet, fs, path::Path};

fn project_directory(root: &Path) -> IndexBatchRequest {
    let source = FilesystemProjectSource::open(root).unwrap();
    let mut projection = SemanticIndexProjection::new(source.root(), "fixture").unwrap();
    let scan = ProjectIndexer::new(source, TreeSitterProjectParser::default())
        .prepare(ScanScope::Full)
        .unwrap();
    projection.project(&scan).unwrap()
}

fn project_fixture(files: &[(&str, &str)]) -> IndexBatchRequest {
    let root = tempfile::tempdir().unwrap();
    for (path, source) in files {
        fs::write(root.path().join(path), source).unwrap();
    }
    project_directory(root.path())
}

fn type_dependents(batch: &IndexBatchRequest, name: &str) -> BTreeSet<String> {
    let target = batch
        .semantic_elements
        .iter()
        .find(|element| {
            element.semantic_element_type == "struct" && element.semantic_element_name == name
        })
        .unwrap();
    let owners: BTreeSet<_> = batch
        .semantic_relationships
        .iter()
        .filter(|edge| {
            edge.relationship_label == "uses_type"
                && edge.target_element_id.as_deref() == Some(&target.semantic_element_id)
        })
        .map(|edge| &edge.source_element_id)
        .collect();
    batch
        .semantic_elements
        .iter()
        .filter(|element| owners.contains(&element.semantic_element_id))
        .map(|element| element.semantic_element_name.clone())
        .collect()
}

#[test]
fn rust_cross_file_type_dependents_include_imports_signatures_fields_impls_and_generics() {
    let batch = project_fixture(&[
        ("lib.rs", "mod a; mod b;"),
        ("a.rs", "pub struct T; pub trait Bound {}"),
        (
            "b.rs",
            "use crate::a::{T, Bound};\nstruct Holder { saved: T }\nfn consumes(value: T) -> T { value }\nimpl Bound for T {}\nfn qualified(value: crate::a::T) {}\nfn generic<U: Bound>(value: Option<T>) {}",
        ),
    ]);
    assert_eq!(
        type_dependents(&batch, "T"),
        BTreeSet::from([
            "b.rs".into(),
            "saved".into(),
            "consumes".into(),
            "qualified".into(),
            "generic".into(),
        ])
    );
}

#[test]
fn rust_type_references_do_not_guess_unknown_paths_or_shadowed_type_parameters() {
    let batch = project_fixture(&[
        ("a.rs", "pub struct T; pub struct Missing;"),
        (
            "b.rs",
            "use absent::Missing;\nfn unknown(value: absent::Missing) {}\nfn shadow<T>(value: T) -> T { value }",
        ),
    ]);
    assert!(type_dependents(&batch, "Missing").is_empty());
    assert!(type_dependents(&batch, "T").is_empty());
}

#[test]
fn arrow_const_components_and_nested_arrows_are_emitted_once() {
    for path in [
        "component.tsx",
        "component.ts",
        "component.jsx",
        "component.js",
    ] {
        let batch = project_fixture(&[(
            path,
            "export const ProjectWatchSwitch = () => { const readProjectIndexing = async () => 1; return readProjectIndexing(); };",
        )]);
        for name in ["ProjectWatchSwitch", "readProjectIndexing"] {
            let definitions: Vec<_> = batch
                .semantic_elements
                .iter()
                .filter(|element| element.semantic_element_name == name)
                .collect();
            assert_eq!(definitions.len(), 1, "{path}: {name}");
            assert_eq!(definitions[0].semantic_element_type, "function");
        }
    }
}

#[test]
#[ignore = "read-only real db-core fixture; run explicitly with --ignored --nocapture"]
fn real_db_core_reports_type_edge_count() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../db-core");
    let batch = project_directory(&root);
    let uses_type = batch
        .semantic_relationships
        .iter()
        .filter(|edge| edge.relationship_label == "uses_type")
        .count();
    eprintln!(
        "{}",
        serde_json::json!({
            "fixture": "core/crates/db-core", "uses_type": uses_type,
            "elements": batch.semantic_elements.len(),
            "local_persistence_dependents": type_dependents(&batch, "LocalPersistence"),
        })
    );
    assert!(uses_type > 0);
}
