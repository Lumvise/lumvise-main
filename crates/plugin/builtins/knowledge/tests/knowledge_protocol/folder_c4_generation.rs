//! Folder C4 generation crosses the packaged Knowledge protocol and publishes real Contexts.
use super::*;
use lumvise_plugin_knowledge::ARTIFACT_GENERATION_POLL_EXPORT_ID;
use serde_json::{Value, json};

#[derive(Default)]
struct FolderSummaryBroker {
    storage: MemoryStorageBroker,
    submissions: Mutex<Vec<Value>>,
    completed: Mutex<HashSet<String>>,
    missing_source_text: Mutex<bool>,
}

impl HostCapabilityBroker for FolderSummaryBroker {
    fn invoke(&self, mut request: HostCapabilityRequest) -> Result<Value, HostCapabilityError> {
        if request.capability_id == "storage.plugin"
            && request.input["operation"] == "mutate_rows"
            && request.input["mutations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|mutation| mutation["table_name"] == "knowledge_functional_artifact_jobs")
        {
            self.check_row_preconditions(&request)?;
            request.input["mutations"]
                .as_array_mut()
                .unwrap()
                .retain(|mutation| mutation["operation"] != "require_value");
        }
        match (
            request.capability_id.as_str(),
            request.input["operation"].as_str(),
        ) {
            ("runtime.project_execution", Some("submit"))
                if *self.missing_source_text.lock().unwrap() =>
            {
                Err(HostCapabilityError::new(
                    "runtime.project_execution",
                    "host_capability_execution_failed",
                    "source `src/read.rs` is missing; expected readable indexed source text",
                    false,
                ))
            }
            ("runtime.project_execution", Some("submit")) => {
                let input = request.input["input"].clone();
                let job_id = input["semantic_element_id"].clone();
                self.submissions.lock().unwrap().push(input);
                Ok(json!({"job_id": job_id}))
            }
            ("runtime.project_execution", Some("status")) => Ok(self.status(&request.input)),
            _ => self.storage.invoke(request),
        }
    }
}

impl FolderSummaryBroker {
    fn check_row_preconditions(
        &self,
        request: &HostCapabilityRequest,
    ) -> Result<(), HostCapabilityError> {
        let tables = self.storage.rows.lock().unwrap();
        for mutation in request.input["mutations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|mutation| mutation["operation"] == "require_value")
        {
            let table = (
                request.plugin_id.clone(),
                mutation["table_name"].as_str().unwrap().into(),
            );
            let actual = tables
                .get(&table)
                .and_then(|rows| rows.get(mutation["row_key"].as_str().unwrap()));
            let matches = match mutation["expected"]["presence"].as_str().unwrap() {
                "absent" => actual.is_none(),
                "present" => actual == Some(&mutation["expected"]["value"]),
                other => panic!("unexpected row presence `{other}`; expected absent or present"),
            };
            if !matches {
                return Err(host_error("storage.plugin", "relational_condition_failed"));
            }
        }
        Ok(())
    }

    fn status(&self, input: &Value) -> Value {
        let id = input["job_id"].as_str().unwrap();
        if !self.completed.lock().unwrap().contains(id) {
            return json!({"status":"running"});
        }
        let job = match id {
            "file:read" => "Read sensor samples",
            "file:send" => "Send sensor alerts",
            "file:store" => "Store sensor history",
            other => panic!("unexpected summary job `{other}`; expected read, send, or store file"),
        };
        json!({"status":"succeeded", "output": {
            "semantic_element_id":id, "content_fingerprint":"fp1:0000000000000001:folder-fixture", "job":job,
            "source_interface":"Rust module", "receives":["Sensor samples"],
            "outcome":"Samples reach their destination", "effects":["Updates sensor state"]}})
    }

    fn submitted_ids(&self) -> Vec<String> {
        let mut ids = self
            .submissions
            .lock()
            .unwrap()
            .iter()
            .map(|input| input["semantic_element_id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    fn rows_in(&self, table: &str) -> Vec<Value> {
        self.storage
            .rows
            .lock()
            .unwrap()
            .iter()
            .filter(|((_, stored_table), _)| stored_table == table)
            .flat_map(|(_, rows)| rows.values().cloned())
            .collect()
    }
}

fn folder_source(id: &str, path: &str, parent: Option<&str>, kind: &str) -> SemanticElement {
    let mut element = test_element(id, "/project");
    element.path = path.into();
    element.name = path.rsplit('/').next().unwrap().into();
    element.element_kind = kind.into();
    element.parent_element_id = parent.map(str::to_owned);
    if !matches!(kind, "folder" | "directory") {
        element.content_fingerprint = Some("fp1:0000000000000001:folder-fixture".into());
        element.start_line = Some(1);
        element.end_line = Some(20);
    }
    element
}

fn seed_folder_scope(broker: &FolderSummaryBroker) {
    broker.storage.sync_elements(
        "/project",
        vec![
            folder_source("folder:src", "src", None, "folder"),
            folder_source("folder:alpha", "src/alpha", Some("folder:src"), "folder"),
            folder_source(
                "folder:nested",
                "src/alpha/nested",
                Some("folder:alpha"),
                "folder",
            ),
            folder_source("folder:beta", "src/beta", Some("folder:src"), "folder"),
            folder_source(
                "file:read",
                "src/alpha/nested/read.rs",
                Some("folder:nested"),
                "file",
            ),
            folder_source(
                "file:send",
                "src/alpha/nested/send.rs",
                Some("folder:nested"),
                "file",
            ),
            folder_source(
                "file:store",
                "src/beta/store.rs",
                Some("folder:beta"),
                "file",
            ),
            folder_source(
                "fn:read",
                "src/alpha/nested/read.rs",
                Some("file:read"),
                "function",
            ),
            folder_source("outside", "outside.rs", None, "file"),
        ],
    );
}

fn start_folder_knowledge(
    workspace: &tempfile::TempDir,
    broker: Arc<FolderSummaryBroker>,
) -> PluginSystem {
    let system = start_packaged_knowledge(workspace, broker);
    let semantic = signed_semantic_fixture(workspace.path(), &SigningKey::from_bytes(&[43; 32]));
    system.install(&semantic).unwrap();
    system.start("builtin.semantic").unwrap();
    system
}

fn ensure_folder(system: &PluginSystem, target: &str) -> Value {
    invoke_value(
        system,
        ENSURE_C4_EXPORT_ID,
        json!({"project_root":"/project", "target_path":target}),
    )
}

#[test]
fn nested_folder_c4_stays_pending_until_file_summaries_publish() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(FolderSummaryBroker::default());
    seed_folder_scope(&broker);
    broker.storage.sync_elements(
        "/project",
        vec![folder_source(
            "folder:empty",
            "src/empty",
            Some("folder:src"),
            "folder",
        )],
    );
    let system = start_folder_knowledge(&workspace, broker.clone());
    let pending = ensure_folder(&system, "src");
    assert!(
        broker
            .rows_in("knowledge_functional_artifact_failures")
            .is_empty(),
        "folders must aggregate children, never record source-generation failures"
    );
    assert_eq!(
        pending["status"],
        "pending",
        "nested folder C4 must await file summaries; submitted={:?}",
        broker.submitted_ids()
    );
    assert_eq!(
        broker.submitted_ids(),
        ["file:read", "file:send", "file:store"]
    );
    assert_pending_files(&pending, &["file:read", "file:send", "file:store"]);
    assert_eq!(
        broker.rows_in("knowledge_functional_artifact_jobs").len(),
        3
    );
    assert_partial_publication(&system, &broker);
    assert_finished_folder(&system, &broker);
    system.stop(PLUGIN_ID).unwrap();
    system.uninstall(PLUGIN_ID).unwrap();
    make_tree_writable(workspace.path());
}

fn assert_pending_files(response: &Value, expected: &[&str]) {
    for field in ["missing_element_ids", "pending_element_ids"] {
        let mut ids = response[field]
            .as_array()
            .unwrap()
            .iter()
            .map(|id| id.as_str().unwrap())
            .collect::<Vec<_>>();
        ids.sort();
        assert_eq!(ids, expected, "{field}: {response}");
    }
}

fn assert_partial_publication(system: &PluginSystem, broker: &FolderSummaryBroker) {
    broker.completed.lock().unwrap().insert("file:read".into());
    let polled = invoke_value(
        system,
        ARTIFACT_GENERATION_POLL_EXPORT_ID,
        json!({"delivery_id":"folder-c4-poll","scheduled_at_unix_seconds":0}),
    );
    assert_eq!(polled["completed"], 1);
    let response = ensure_folder(system, "src");
    assert_eq!(response["status"], "pending");
    assert_pending_files(&response, &["file:send", "file:store"]);
    assert_eq!(
        broker.submitted_ids(),
        ["file:read", "file:send", "file:store"]
    );
}

fn assert_finished_folder(system: &PluginSystem, broker: &FolderSummaryBroker) {
    broker
        .completed
        .lock()
        .unwrap()
        .extend(["file:send".into(), "file:store".into()]);
    let polled = invoke_value(
        system,
        ARTIFACT_GENERATION_POLL_EXPORT_ID,
        json!({"delivery_id":"folder-c4-poll","scheduled_at_unix_seconds":0}),
    );
    assert_eq!(polled["completed"], 2);
    assert_eq!(polled["pending"], 0);
    let ready = ensure_folder(system, "src");
    assert_eq!(ready["status"], "ready", "{ready}");
    let body = ready["document"]["content"].as_str().unwrap();
    assert!(
        body.contains("Job: Read sensor samples; Send sensor alerts"),
        "{body}"
    );
    assert!(body.contains("Job: Store sensor history"), "{body}");
    assert_eq!(body.matches("**Job:**").count(), 2, "{body}");
    assert_child_links(system, body);
    assert!(
        broker
            .rows_in("knowledge_functional_artifact_jobs")
            .is_empty()
    );
    assert_eq!(
        broker.submitted_ids(),
        ["file:read", "file:send", "file:store"]
    );
}

fn assert_child_links(system: &PluginSystem, body: &str) {
    assert!(
        body.contains("href='Lumvise Knowledge/project/Reports/src/alpha/C4 Architecture'"),
        "{body}"
    );
    let child = ensure_folder(system, "src/alpha");
    assert_eq!(child["status"], "ready", "{child}");
    assert_eq!(
        child["document"]["metadata"]["obsidian"]["path"],
        "src/alpha/C4 Architecture.md"
    );
    let nested = ensure_folder(system, "src/alpha/nested");
    assert_eq!(nested["status"], "ready", "{nested}");
    let body = nested["document"]["content"].as_str().unwrap();
    assert!(body.contains("Job: Read sensor samples"), "{body}");
    assert!(body.contains("Job: Send sensor alerts"), "{body}");
}

#[test]
fn folder_c4_ignores_stale_invalid_folder_failures_without_retry() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(FolderSummaryBroker::default());
    broker.storage.sync_elements(
        "/project",
        vec![
            folder_source("folder:src", "src", None, "folder"),
            folder_source("folder:empty", "src/empty", Some("folder:src"), "folder"),
            folder_source("file:read", "src/read.rs", Some("folder:src"), "file"),
        ],
    );
    seed_stale_folder_failure(&broker);
    let system = start_folder_knowledge(&workspace, broker.clone());
    let pending = ensure_folder(&system, "src");
    broker.completed.lock().unwrap().insert("file:read".into());
    let response = ensure_folder(&system, "src");
    assert_eq!(response["status"], "ready", "{response}");
    assert_eq!(pending["failed_element_ids"], json!([]), "{pending}");
    assert_eq!(broker.submitted_ids(), ["file:read"]);
    system.stop(PLUGIN_ID).unwrap();
    system.uninstall(PLUGIN_ID).unwrap();
    make_tree_writable(workspace.path());
}

fn seed_stale_folder_failure(broker: &FolderSummaryBroker) {
    let client = hex::encode(Sha256::digest(b"signed-knowledge-test-client"));
    broker.storage.rows.lock().unwrap().insert(
        (PLUGIN_ID.into(), "knowledge_functional_artifact_failures".into()),
        BTreeMap::from([(format!("client:{client}:/project\0folder:empty"), json!({
            "project_root":"/project", "semantic_element_id":"folder:empty",
            "content_fingerprint":"", "reason_code":"invalid_generation_target",
            "reason":"Folder src/empty has lines None..None and fingerprint None; expected indexed source text"
        }))]),
    );
    assert_eq!(
        broker
            .rows_in("knowledge_functional_artifact_failures")
            .len(),
        1
    );
}

#[test]
fn folder_c4_records_ungeneratable_files() {
    for path in ["src/read.rs", "src/read.bin"] {
        let workspace = tempfile::tempdir().unwrap();
        let broker = Arc::new(FolderSummaryBroker::default());
        let mut source = folder_source("file:read", path, Some("folder:src"), "file");
        if path.ends_with(".rs") {
            source.start_line = None;
            source.end_line = None;
        }
        broker.storage.sync_elements(
            "/project",
            vec![folder_source("folder:src", "src", None, "folder"), source],
        );
        let system = start_folder_knowledge(&workspace, broker.clone());
        assert_ungeneratable_file_recorded(&system, &broker);
        system.stop(PLUGIN_ID).unwrap();
        system.uninstall(PLUGIN_ID).unwrap();
        make_tree_writable(workspace.path());
    }
}

fn assert_ungeneratable_file_recorded(system: &PluginSystem, broker: &FolderSummaryBroker) {
    let response = ensure_folder(system, "src");
    assert_eq!(response["status"], "not_ready");
    assert_eq!(response["reason_code"], "invalid_generation_target");
    assert!(broker.submitted_ids().is_empty());
    let failures = broker.rows_in("knowledge_functional_artifact_failures");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["semantic_element_id"], "file:read");
    assert_eq!(failures[0]["reason_code"], "invalid_generation_target");
    assert_eq!(ensure_folder(system, "src")["status"], "not_ready");
    assert_eq!(
        broker.rows_in("knowledge_functional_artifact_failures"),
        failures
    );
}

#[test]
fn folder_c4_requires_explicit_retry_when_source_text_becomes_available() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(FolderSummaryBroker::default());
    broker.storage.sync_elements(
        "/project",
        vec![
            folder_source("folder:src", "src", None, "folder"),
            folder_source("file:read", "src/read.rs", Some("folder:src"), "file"),
        ],
    );
    let system = start_folder_knowledge(&workspace, broker.clone());
    *broker.missing_source_text.lock().unwrap() = true;
    let failed = ensure_folder(&system, "src");
    assert_eq!(failed["status"], "not_ready", "{failed}");
    assert_eq!(
        failed["reason_code"],
        "submit_host_capability_execution_failed"
    );
    let failures = broker.rows_in("knowledge_functional_artifact_failures");
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0]["semantic_element_id"], "file:read");
    *broker.missing_source_text.lock().unwrap() = false;
    assert_file_retry_required(&system, &broker);
    system.stop(PLUGIN_ID).unwrap();
    system.uninstall(PLUGIN_ID).unwrap();
    make_tree_writable(workspace.path());
}

fn assert_file_retry_required(system: &PluginSystem, broker: &FolderSummaryBroker) {
    assert_eq!(ensure_folder(system, "src")["status"], "not_ready");
    assert!(broker.submitted_ids().is_empty());
    let response = invoke_value(
        system,
        ENSURE_C4_EXPORT_ID,
        json!({"project_root":"/project", "target_path":"src", "retry_failed":true}),
    );
    assert_eq!(response["status"], "pending", "{response}");
    assert_eq!(broker.submitted_ids(), ["file:read"]);
    assert!(
        broker
            .rows_in("knowledge_functional_artifact_failures")
            .is_empty()
    );
    broker.completed.lock().unwrap().insert("file:read".into());
    assert_eq!(ensure_folder(system, "src")["status"], "ready");
}

#[test]
fn folder_c4_remains_pending_when_summaries_exist_but_submitted_jobs_are_running() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(FolderSummaryBroker::default());
    seed_folder_scope(&broker);
    let system = start_folder_knowledge(&workspace, broker.clone());
    assert_eq!(ensure_folder(&system, "src")["status"], "pending");
    for id in ["file:read", "file:send", "file:store"] {
        create_available_summary(&system, id);
    }
    let response = ensure_folder(&system, "src");
    assert_eq!(response["status"], "pending");
    assert_pending_files(&response, &["file:read", "file:send", "file:store"]);
    assert_eq!(
        broker.submitted_ids(),
        ["file:read", "file:send", "file:store"]
    );
    system.stop(PLUGIN_ID).unwrap();
    system.uninstall(PLUGIN_ID).unwrap();
    make_tree_writable(workspace.path());
}

fn create_available_summary(system: &PluginSystem, id: &str) {
    invoke_value(
        system,
        "create_document",
        json!({
            "project_root":"/project", "document_id":format!("available-{id}"),
            "document_kind":"context", "title":"Available summary", "content":"Published summary",
            "tags":["cultivation-functional"],
            "references":[{"target_kind":"semantic_element", "semantic_element_id":id}],
            "metadata":{"job":"Observe sensor samples", "provenance":{
                "semantic_element_id":id, "content_fingerprint":"fp1:0000000000000001:folder-fixture"}}
        }),
    );
}

#[test]
fn folder_c4_respects_the_existing_120_element_scope_budget() {
    let workspace = tempfile::tempdir().unwrap();
    let broker = Arc::new(FolderSummaryBroker::default());
    let mut elements = vec![
        folder_source("folder:src", "src", None, "folder"),
        folder_source("folder:alpha", "src/alpha", Some("folder:src"), "folder"),
    ];
    elements.extend((0..130).map(|index| {
        folder_source(
            &format!("file:{index:03}"),
            &format!("src/alpha/{index:03}.rs"),
            Some("folder:alpha"),
            "file",
        )
    }));
    broker.storage.sync_elements("/project", elements);
    let system = start_folder_knowledge(&workspace, broker.clone());
    let response = ensure_folder(&system, "src");
    assert_eq!(response["status"], "pending", "{response}");
    assert_eq!(broker.submitted_ids().len(), 118);
    assert_eq!(broker.submitted_ids().last().unwrap(), "file:117");
    system.stop(PLUGIN_ID).unwrap();
    system.uninstall(PLUGIN_ID).unwrap();
    make_tree_writable(workspace.path());
}
