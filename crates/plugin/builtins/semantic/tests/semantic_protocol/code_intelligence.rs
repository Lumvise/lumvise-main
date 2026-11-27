use super::*;
use serde_json::json;

#[path = "snapshot_cache.rs"]
mod snapshot_cache;

#[test]
fn search_code_skips_binary_documents_with_parsed_markdown_metadata() {
    let workspace = tempfile::tempdir().unwrap();
    let batch = document_search_fixture(workspace.path());
    let search = search_fixture_project(workspace.path(), batch);
    assert_eq!(search["failure_count"], 0, "{search}");
    assert_eq!(search["failures"], json!([]));
    let matched_paths: Vec<_> = search["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|found| found["path"].as_str().unwrap())
        .collect();
    assert_eq!(matched_paths, ["notes.ipynb", "report.xml", "table.csv"]);
}

fn document_search_fixture(workspace: &std::path::Path) -> serde_json::Value {
    use lumvise_project_indexer::{
        FilesystemProjectSource, ProjectIndexer, ScanScope, SemanticIndexProjection,
        TreeSitterProjectParser,
    };
    for &(path, bytes) in DOCUMENT_SEARCH_FILES {
        std::fs::write(workspace.join(path), bytes).unwrap();
    }
    let source = FilesystemProjectSource::open(workspace).unwrap();
    let scan = ProjectIndexer::new(source, TreeSitterProjectParser::default())
        .prepare(ScanScope::Full)
        .unwrap();
    let mut projection = SemanticIndexProjection::new(workspace, "documents").unwrap();
    serde_json::to_value(projection.project(&scan).unwrap()).unwrap()
}

// Real conversion output keeps the raw file kind/status as file/parsed, including CSV.
const DOCUMENT_SEARCH_FILES: &[(&str, &[u8])] = &[
    (
        "illustrated.docx",
        include_bytes!("../../../../../project-indexer/tests/fixtures/documents/illustrated.docx"),
    ),
    (
        "illustrated.pptx",
        include_bytes!("../../../../../project-indexer/tests/fixtures/documents/illustrated.pptx"),
    ),
    (
        "illustrated.xlsx",
        include_bytes!("../../../../../project-indexer/tests/fixtures/documents/illustrated.xlsx"),
    ),
    (
        "basic_text_image.pdf",
        include_bytes!(
            "../../../../../project-indexer/tests/fixtures/documents/basic_text_image.pdf"
        ),
    ),
    (
        "REPORT.DOCX",
        include_bytes!("../../../../../project-indexer/tests/fixtures/documents/report.docx"),
    ),
    ("legacy.xls", b"\xff"),
    ("table.csv", b"Name,Value\nneedle,12\n"),
    (
        "notes.ipynb",
        br##"{"cells":[{"cell_type":"markdown","source":["# needle\n"]}]}"##,
    ),
    ("report.xml", b"<report>needle</report>"),
];

#[cfg(unix)]
#[test]
fn search_code_reports_only_real_text_read_failures() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().to_str().unwrap();
    let batch = source_failure_fixture(root);
    let unreadable = workspace.path().join("unreadable.rs");
    std::fs::write(&unreadable, "needle").unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o000)).unwrap();
    let search = search_fixture_project(workspace.path(), batch);
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(search["failure_count"], 1, "{search}");
    assert_eq!(search["failures"][0]["path"], "unreadable.rs");
    assert!(
        search["failures"][0]["error"]
            .as_str()
            .unwrap()
            .contains("Permission denied")
    );
    assert_eq!(
        search["total"], 4,
        "text statuses and files without metadata remain searchable"
    );
    let matched_paths: Vec<_> = search["matches"]
        .as_array()
        .unwrap()
        .iter()
        .map(|found| found["path"].as_str().unwrap())
        .collect();
    assert_eq!(
        matched_paths,
        ["bundle.js", "code.rs", "legacy.rs", "notes.txt"]
    );
}

fn source_failure_fixture(root: &str) -> serde_json::Value {
    let mut batch = index_batch();
    batch["project_root"] = json!(root);
    batch["semantic_relationships"] = json!([]);
    batch["semantic_elements"] = json!([]);
    let files: &[(&str, &str, &str, &[u8])] = &[
        ("image.png", "image", "", b"\x89PNG\r\n\x1a\n"),
        ("icon.ico", "image", "", b"\x00\x00\x01\x00\xff"),
        ("drawing.svg", "image", "plain_text", b"needle"),
        ("movie.mp4", "video", "", b"\x00\x00\x00\x18ftypmp42\xff"),
        ("sound.mp3", "audio", "", b"ID3\xff"),
        ("binary.bin", "binary", "", b"\xff"),
        ("manual.pdf", "document", "parsed", b"\xff"),
        ("report.docx", "document", "", b"\xff"),
        ("slides.pptx", "document", "", b"\xff"),
        ("table.xlsx", "document", "", b"\xff"),
        ("opaque.bin", "file", "binary", b"\xff"),
        ("unknown.bin", "file", "unsupported", b"\xff"),
        ("future.bin", "file", "future_media", b"\xff"),
        ("converted.pdf", "file", "converted", b"\xff"),
        ("@documents/report", "file", "plain_text", b"needle"),
        ("unreadable.rs", "file", "parsed", b"needle"),
        ("code.rs", "file", "parsed", b"needle"),
        ("notes.txt", "file", "plain_text", b"needle"),
        ("bundle.js", "file", "minified", b"needle"),
        ("legacy.rs", "file", "", b"needle"),
    ];
    for &(path, kind, status, bytes) in files {
        if !path.starts_with('@') && path != "unreadable.rs" {
            std::fs::write(std::path::Path::new(root).join(path), bytes).unwrap();
        }
        batch["semantic_elements"].as_array_mut().unwrap().push(json!({
            "semantic_source_id":"source-main", "semantic_element_id":format!("file:{path}"),
            "path":path, "semantic_element_type":kind, "semantic_element_name":path,
            "metadata":if status.is_empty() { json!({}) } else { json!({"extraction":{"status":status}}) }}));
    }
    batch["semantic_elements"]
        .as_array_mut()
        .unwrap()
        .push(json!({
        "semantic_source_id":"source-main", "semantic_element_id":"section:manual",
        "path":"manual.pdf", "semantic_element_type":"section", "semantic_element_name":"manual",
        "start_line":1, "end_line":1 }));
    batch
}

fn search_fixture_project(
    workspace: &std::path::Path,
    batch: serde_json::Value,
) -> serde_json::Value {
    let (_, installed) = signed_install(workspace, &SigningKey::from_bytes(&[49; 32]));
    let broker = Arc::new(MemoryCapabilityBroker::default());
    let runtime = system(broker.clone());
    runtime.install(&installed).unwrap();
    runtime.start(PLUGIN_ID).unwrap();
    success(
        runtime
            .invoke(PLUGIN_ID, INGEST_EXPORT_ID, broker.observe_fixture(batch))
            .unwrap(),
    );
    let search = success(
        runtime
            .invoke(
                PLUGIN_ID,
                "search_code",
                json!({"project_root":workspace.to_str().unwrap(), "query":"needle"}),
            )
            .unwrap(),
    );
    runtime.stop(PLUGIN_ID).unwrap();
    search
}

#[test]
fn release_template_matches_the_compiled_capability_contract() {
    let mut manifest = package_manifest_source("test-target", &"a".repeat(64));
    manifest.targets.clear();
    manifest.files.clear();
    let template: serde_json::Value =
        serde_json::from_str(include_str!("../../lumvise-plugin-manifest.json")).unwrap();
    assert_eq!(serde_json::to_value(manifest).unwrap(), template);
}

#[test]
fn code_intelligence_exports_cross_signed_protobuf_and_host_boundaries() {
    let workspace = tempfile::tempdir().unwrap();
    std::fs::create_dir(workspace.path().join("src")).unwrap();
    std::fs::write(
        workspace.path().join("src/parser.rs"),
        "fn parse() {}\n".repeat(80),
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("src/render.rs"),
        "fn render() {}\n".repeat(80),
    )
    .unwrap();
    std::fs::write(
        workspace.path().join("src/image.png"),
        [0x89, 0x50, 0x4e, 0x47],
    )
    .unwrap();
    let (_, installed) = signed_install(workspace.path(), &SigningKey::from_bytes(&[48; 32]));
    let broker = Arc::new(MemoryCapabilityBroker::default());
    let runtime = system(broker.clone());
    runtime.install(&installed).unwrap();
    runtime.start(PLUGIN_ID).unwrap();
    let root = workspace.path().to_str().unwrap();
    let mut batch = index_batch();
    batch["project_root"] = json!(root);
    batch["semantic_elements"][0]["metadata"] = json!({"extraction":{"status":"parsed","resolution":{"resolved":2,"unresolved":1,"ambiguous":0}}});
    batch["semantic_elements"].as_array_mut().unwrap().extend([
        json!({"semantic_source_id":"source-main","semantic_element_id":"file:image","path":"src/image.png",
            "semantic_element_type":"file","semantic_element_name":"image.png","metadata":{"extraction":{"status":"binary"}}}),
        json!({"semantic_source_id":"source-main","semantic_element_id":"fn:unused-a","path":"src/parser.rs",
            "semantic_element_type":"function","semantic_element_name":"unused a","start_line":40,"end_line":42}),
        json!({"semantic_source_id":"source-main","semantic_element_id":"fn:unused-b","path":"src/parser.rs",
            "semantic_element_type":"function","semantic_element_name":"unused b","start_line":50,"end_line":52}),
    ]);
    batch["semantic_elements"].as_array_mut().unwrap().extend((0..32).map(|index| {
        json!({"semantic_source_id":"source-main","semantic_element_id":format!("file:missing-{index}"),
            "path":format!("src/missing/failure-{index}.rs"),"semantic_element_type":"file",
            "semantic_element_name":format!("failure-{index}.rs")})
    }));
    success(
        runtime
            .invoke(PLUGIN_ID, INGEST_EXPORT_ID, broker.observe_fixture(batch))
            .unwrap(),
    );
    let invoke = |id: &str, mut input: serde_json::Value| {
        input["project_root"] = json!(root);
        success(runtime.invoke(PLUGIN_ID, id, input).unwrap())
    };
    assert_eq!(
        invoke("search_graph", json!({"query":"render"}))["matches"][0]["element"]["semantic_element_id"],
        "fn:render"
    );
    assert_eq!(
        invoke("get_graph_schema", json!({}))["element_kinds"]["function"],
        4
    );
    assert_eq!(
        invoke(
            "get_code_snippet",
            json!({"semantic_element_id":"fn:parse"})
        )["start_line"],
        10
    );
    let search = invoke("search_code", json!({"query":"render","limit":1}));
    assert!(search["total"].as_u64().unwrap() > 0);
    assert_eq!(search["matches"].as_array().unwrap().len(), 1);
    let failures = search["failures"].as_array().unwrap();
    assert_eq!(
        search["failure_count"].as_u64().unwrap() as usize,
        failures.len()
    );
    let missing_failure = failures
        .iter()
        .find(|failure| failure["path"] == "src/missing/failure-0.rs")
        .unwrap();
    assert!(
        missing_failure["error"]
            .as_str()
            .is_some_and(|error| !error.is_empty())
    );
    assert_eq!(
        invoke("trace_path", json!({"semantic_element_id":"fn:parse"}))["elements"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let metrics = invoke("get_graph_metrics", json!({"limit":1}));
    assert_eq!(metrics["cycles"]["total"], 1);
    assert!(metrics["cycles"]["next_offset"].is_null());
    assert_eq!(metrics["dead_code_candidates"]["total"], 2);
    assert_eq!(metrics["dead_code_candidates"]["next_offset"], 1);
    assert_eq!(
        metrics["dead_code_candidates"]["matches"][0]
            .as_object()
            .unwrap()
            .len(),
        5
    );
    assert_eq!(
        invoke("check_index_coverage", json!({}))["status_counts"]["parsed"],
        1
    );
    let observation = json!({"trace_id":"fixture","edges":[{"source_element_id":"fn:render","target_element_id":"fn:parse"}]});
    assert_eq!(
        invoke("ingest_runtime_trace", observation)["accepted"],
        true
    );
    let trace = invoke("trace_path", json!({"semantic_element_id":"fn:render"}));
    assert!(
        trace["relationships"]
            .as_array()
            .unwrap()
            .iter()
            .any(|edge| edge["metadata"]["origin"] == "runtime")
    );
    runtime.stop(PLUGIN_ID).unwrap();
}
