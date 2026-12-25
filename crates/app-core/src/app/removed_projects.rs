//! Lists removed local projects and permanently deletes their stored history, and deletes the saves
//! of a project that changed nothing.
//!
//! Only a person in the desktop app reaches this route. DB Core decides what may be deleted;
//! this module repeats its batches and clears the app-owned and plugin rows of the project.

use std::sync::Arc;
use std::time::{Duration, Instant};

use lumvise_db_core::{
    HistoryDeletion, PluginDataMutation, RelationalOperation, RelationalPersistence,
    RelationalResult, SemanticOperation, SemanticResult,
};
use lumvise_resource_routing::InvocationControl;
use serde::Deserialize;
use serde_json::{Value, json};

use super::mcp_http::{HttpRequest, HttpResponse, error_response, json_response};
use crate::AppCore;
use crate::index_publication::forget_project_checkouts;

pub(crate) const REMOVED_PROJECTS_ENDPOINT: &str = "/api/removed-projects";
pub(crate) const UNCHANGED_HISTORY_ENDPOINT: &str = "/api/unchanged-history";

/// One request works this long; the caller repeats it until nothing remains.
const DELETE_TIME: Duration = Duration::from_secs(10);
/// Lets waiting graph writers in between two batches.
const BATCH_PAUSE: Duration = Duration::from_millis(50);

/// Tables whose rows describe exactly one project. Assistant conversations and memory grants
/// only mention projects, so they are not listed.
const PROJECT_TABLES: [(&str, &str); 12] = [
    ("builtin.knowledge", "knowledge_publications"),
    ("builtin.knowledge", "knowledge_c4_report_intents"),
    (
        "builtin.knowledge",
        "knowledge_functional_artifact_failures",
    ),
    ("builtin.knowledge", "knowledge_functional_artifact_jobs"),
    ("builtin.knowledge", "knowledge_live_events"),
    ("builtin.semantic", "semantic_sources"),
    ("builtin.semantic", "semantic_index_logs"),
    ("builtin.semantic", "semantic_index_logs_by_provider"),
    ("builtin.semantic", "semantic_graph_providers"),
    ("builtin.semantic", "semantic_search_index_state"),
    ("builtin.semantic", "semantic_retention_preferences"),
    ("builtin.semantic", "code_runtime_traces"),
];

/// Search vectors keyed only by record ID. Search recreates missing ones, so all are cleared.
const VECTOR_CACHE: (&str, &str) = ("builtin.knowledge", "knowledge_vectors");

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DeletionInput {
    project_root: String,
    project_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UnchangedHistoryInput {
    project_root: String,
}

/// Only a person in the app window deletes history; agents hold the same bridge credential.
fn refuse_agents(app: &AppCore, request: &HttpRequest) -> Option<HttpResponse> {
    if crate::plugin::mcp_http_bridge::is_authenticated_bridge_request(app, request).is_err() {
        return Some(error_response(
            "401 Unauthorized",
            "invalid or missing runtime bridge credential",
        ));
    }
    (!request.native_interaction).then(|| {
        error_response(
            "403 Forbidden",
            "stored history can only be deleted by a person in the Lumvise app",
        )
    })
}

pub(crate) fn unchanged_history_response(app: &AppCore, request: &HttpRequest) -> HttpResponse {
    if let Some(refusal) = refuse_agents(app, request) {
        return refusal;
    }
    let input: UnchangedHistoryInput = match serde_json::from_slice(&request.body) {
        Ok(input) => input,
        Err(error) => {
            return error_response(
                "400 Bad Request",
                format!("invalid body; expected {{projectRoot}}: {error}"),
            );
        }
    };
    let deleted = repeat_batches(|| {
        history_deletion(
            app,
            SemanticOperation::DeleteUnchangedHistory {
                project_root: input.project_root.clone(),
            },
        )
    });
    match deleted {
        Ok(body) => json_response("200 OK", body),
        Err(message) => error_response("500 Internal Server Error", message),
    }
}

pub(crate) fn removed_projects_response(app: &AppCore, request: &HttpRequest) -> HttpResponse {
    if let Some(refusal) = refuse_agents(app, request) {
        return refusal;
    }
    let result = if request.method == "GET" {
        list(app)
    } else {
        match serde_json::from_slice(&request.body) {
            Ok(input) => delete(app, &input),
            Err(error) => {
                return error_response(
                    "400 Bad Request",
                    format!("invalid body; expected {{projectRoot, projectId}}: {error}"),
                );
            }
        }
    };
    match result {
        Ok(body) => json_response("200 OK", body),
        Err(message) => error_response("500 Internal Server Error", message),
    }
}

fn list(app: &AppCore) -> Result<Value, String> {
    let result = app.semantic.execute(
        SemanticOperation::RemovedProjects,
        &InvocationControl::sixty_seconds(),
    );
    let SemanticResult::RemovedProjects(projects) = result.map_err(|error| error.to_string())?
    else {
        return Err("invalid removed project result; expected RemovedProjects".into());
    };
    let projects = projects
        .into_iter()
        .map(|project| {
            json!({
                "projectRoot": project.project_root,
                "projectId": project.project_id,
                "storedRows": project.stored_rows,
            })
        })
        .collect::<Vec<_>>();
    Ok(json!({ "projects": projects }))
}

fn delete(app: &AppCore, input: &DeletionInput) -> Result<Value, String> {
    // The first batch refuses projects that are still in use, before anything is cleared. It
    // deletes nothing itself, so a failure during the clean-up leaves the project listed.
    delete_batch(app, input)?;
    delete_plugin_rows(&app.relational, input)?;
    repeat_batches(|| delete_batch(app, input))
}

fn repeat_batches(
    mut delete: impl FnMut() -> Result<HistoryDeletion, String>,
) -> Result<Value, String> {
    let started = Instant::now();
    let mut progress = delete()?;
    let mut deleted_rows = progress.deleted_rows;
    while progress.remaining_rows > 0 && started.elapsed() < DELETE_TIME {
        std::thread::sleep(BATCH_PAUSE);
        progress = delete()?;
        deleted_rows += progress.deleted_rows;
    }
    Ok(json!({ "deletedRows": deleted_rows, "remainingRows": progress.remaining_rows }))
}

/// Deletes one batch, and the checkpoint of any import that started since the last one:
/// it names a selection this deletion removes, so every later import would conflict.
fn delete_batch(app: &AppCore, input: &DeletionInput) -> Result<HistoryDeletion, String> {
    app.plugin_host_services
        .project_import_service()
        .with_project_imports_stopped(&input.project_root, || {
            let operation = SemanticOperation::DeleteRemovedProjectHistory {
                project_root: input.project_root.clone(),
                project_id: input.project_id.clone(),
            };
            let progress = history_deletion(app, operation)?;
            forget_project_checkouts(app.relational.clone(), &input.project_id)
                .map_err(|error| error.to_string())?;
            Ok(progress)
        })
}

fn history_deletion(
    app: &AppCore,
    operation: SemanticOperation,
) -> Result<HistoryDeletion, String> {
    match app
        .semantic
        .execute(operation, &InvocationControl::sixty_seconds())
        .map_err(|error| error.to_string())?
    {
        SemanticResult::HistoryDeletion(progress) => Ok(progress),
        other => Err(format!(
            "invalid history deletion result `{other:?}`; expected HistoryDeletion"
        )),
    }
}

fn delete_plugin_rows(
    relational: &Arc<dyn RelationalPersistence>,
    input: &DeletionInput,
) -> Result<(), String> {
    let execute = |operation| {
        relational
            .execute(operation, &InvocationControl::sixty_seconds())
            .map_err(|error| error.to_string())
    };
    for table in PROJECT_TABLES.into_iter().chain([VECTOR_CACHE]) {
        let (plugin_id, table_name) = table;
        let mut after_key = None;
        loop {
            let page = match execute(RelationalOperation::PagePluginData {
                plugin_id: plugin_id.into(),
                table_name: table_name.into(),
                key_prefix: None,
                after_key,
                limit: 1000,
            })? {
                RelationalResult::PluginDataPage(page) => page,
                other => return Err(format!("invalid `{table_name}` page `{other:?}`")),
            };
            after_key = page.next_after_key;
            let mutations = page
                .rows
                .into_iter()
                .filter(|row| table == VECTOR_CACHE || belongs_to(input, &row.row_key, &row.value))
                .map(|row| PluginDataMutation::Delete {
                    table_name: table_name.into(),
                    row_key: row.row_key,
                })
                .collect::<Vec<_>>();
            if !mutations.is_empty() {
                execute(RelationalOperation::ApplyMutations {
                    plugin_id: plugin_id.into(),
                    mutations,
                })?;
            }
            if after_key.is_none() {
                break;
            }
        }
    }
    Ok(())
}

fn belongs_to(input: &DeletionInput, row_key: &str, value: &Value) -> bool {
    let request = &value["publication"]["request"];
    // These claims are the only way to release versions this project's documents cite elsewhere.
    if [&value["citations"], &request["citations"]]
        .into_iter()
        .filter_map(Value::as_array)
        .any(|claims| !claims.is_empty())
    {
        return false;
    }
    let roots = [
        &value["project_root"],
        &value["sourceId"],
        &request["batch"]["project_root"],
        &request["publication"]["project_root"],
    ];
    let ids = [
        &value["project_id"],
        &value["scope"]["project_id"],
        &request["project_id"],
    ];
    roots
        .into_iter()
        .any(|root| *root == input.project_root.as_str())
        || ids.into_iter().any(|id| *id == input.project_id.as_str())
        || row_key == input.project_id
        || row_key.starts_with(&semantic_key_prefix(&input.project_root))
}

/// The Semantic plugin names a project in its row keys by the hexadecimal bytes of its root.
fn semantic_key_prefix(project_root: &str) -> String {
    format!("p:{}:", hex::encode(project_root))
}
