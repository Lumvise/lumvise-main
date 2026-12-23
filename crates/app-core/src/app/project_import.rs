//! Shared project-indexing lifecycle behind Semantic and native UI adapters.
//!
//! UI/background and authorized compiled callers share `ProjectFolderImportService`.
//! The service reads source in the app process; compiled callers receive no
//! filesystem handles or broader sandbox access. Semantic still owns ingestion.
//!
//! Preparation runs on a dedicated worker. Status requests and the background
//! driver schedule bounded publication steps with fresh controlled Semantic invocations.
//! The final receipt is required before acknowledging the scanner.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use lumvise_contracts::IndexBatchRequest;
use lumvise_db_core::{SemanticOperation, SemanticResult};
use lumvise_project_indexer::{
    FilesystemProjectSource, ParallelTreeSitterProjectParser, PreparedProjectScan, ProjectIndexer,
    ScanError, ScanScope, SemanticIndexPages, SemanticIndexProjection, SourceKind,
};
use lumvise_resource_routing::InvocationControl;
use serde_json::{Value, json};

use super::mcp_http::{HttpRequest, HttpResponse, error_response, json_response};
use crate::{AppCore, PluginInvocationRequest, PluginInvocationStatus};
mod publication;
pub(crate) use publication::{ImportAuthorization, ImportPublicationPort, ProjectImportPublisher};
mod jobs;
mod revisions;
mod service;
pub(super) mod settings;
#[cfg(test)]
mod watch_tests;
pub(super) mod watching;
pub(crate) use service::ProjectFolderImportService;
#[cfg(test)]
use service::{accepted_paths, collect_excluded, import_session, snapshot_pages};
use service::{canonical_root, finished, scan_failure};

pub(crate) const PROJECT_IMPORT_ENDPOINT: &str = "/api/project-import";

const SEMANTIC_PLUGIN_ID: &str = "builtin.semantic";
const INGEST_EXPORT_ID: &str = "ingest_index_batch";
const RECORD_INDEX_LOG_EXPORT_ID: &str = "record_index_log";
/// Preserve the existing producer/checkpoint namespace when moving the API
/// from Canvas to Semantic; a new namespace would create a second source.
const PROVIDER_INSTANCE_ID: &str = "builtin-canvas";
/// Identity of app-owned publication calls, shared by Semantic and native UI.
const IMPORTER_PLUGIN_ID: &str = "app.project-import";
/// Names the app-owned PZ snapshot importer in index-log rows; the refresh
/// poller skips projects whose latest import came from this importer.
const PZ_IMPORTER_PLUGIN_ID: &str = "app.pz-import";
/// Upper bound for the skip report so one huge ignored tree cannot bloat the
/// response; the walk stops expanding after this many exclusion points.
const MAX_SKIP_REPORTS: usize = 500;

/// Parses `{folderPath, projectRoot?, replacePaths?, source?}` (camelCase,
/// renderer contract); `source` selects the disk scan (`None`/`"folder"`) or
/// the PZ snapshot import (`"pz"`).
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ImportInput {
    folder_path: String,
    project_root: Option<String>,
    replace_paths: Option<Vec<String>>,
    source: Option<String>,
}

pub(crate) type ProjectImportSessions = BTreeMap<(PathBuf, String), ProjectImportSession>;

pub(crate) struct ProjectImportSession {
    indexer: ProjectIndexer<FilesystemProjectSource, ParallelTreeSitterProjectParser>,
    projection: SemanticIndexProjection,
    source_checkout: Option<crate::index_publication::IndexSourceCheckout>,
    document_converter: Arc<lumvise_project_indexer::DocumentConverter>,
    refresh_retry: Option<RefreshRetry>,
    settled_scan: Option<String>,
    /// Whether scans may have skipped files on the word of an earlier app run.
    binary_files_restored: bool,
    binary_files_saved: Option<Instant>,
}

/// First wait before a failed project is refreshed again; doubles per
/// consecutive failure up to [`REFRESH_RETRY_MAX`].
const REFRESH_RETRY_BASE: Duration = Duration::from_secs(60);
const REFRESH_RETRY_MAX: Duration = Duration::from_secs(3600);

/// Background-refresh deferral after a failed import. A deterministic failure,
/// such as a commit that cannot finish within the plugin invocation deadline,
/// would otherwise repeat every refresh round, restarting the semantic plugin
/// and growing the graph WAL each time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RefreshRetry {
    failures: u32,
    not_before: Instant,
}

impl ProjectImportSession {
    fn complete_refresh_attempt(
        &mut self,
        result: &Result<Value, HttpResponse>,
        now: Instant,
        root: &str,
    ) {
        self.refresh_retry = match result {
            Ok(_) => None,
            Err(_) => {
                let retry = RefreshRetry::after_failure(self.refresh_retry, now);
                tracing::warn!(
                    event = "project_refresh_deferred",
                    project_root = root,
                    failures = retry.failures,
                    retry_in_secs = (retry.not_before - now).as_secs()
                );
                Some(retry)
            }
        };
    }
}

impl RefreshRetry {
    /// Waits 1, 2, 4 ... minutes after consecutive failures, at most one hour.
    fn after_failure(previous: Option<Self>, now: Instant) -> Self {
        let failures = previous.map_or(1, |retry| retry.failures.saturating_add(1));
        let delay = REFRESH_RETRY_BASE
            .saturating_mul(1 << (failures - 1).min(6))
            .min(REFRESH_RETRY_MAX);
        Self {
            failures,
            not_before: now + delay,
        }
    }
}

/// Reads the indexed catalog, e.g. to reconcile file subscriptions.
pub(super) fn indexed_project_roots(app: &AppCore) -> Result<Vec<String>, String> {
    let roots = app
        .semantic
        .execute(
            SemanticOperation::ProjectRoots,
            &InvocationControl::sixty_seconds(),
        )
        .map_err(|error| error.to_string())?;
    let SemanticResult::ProjectRoots(projects) = roots else {
        return Err(format!("project catalog {roots:?}; expected ProjectRoots"));
    };
    Ok(projects)
}

pub(super) fn refresh_local_projects(
    app: &AppCore,
    watched: &BTreeSet<String>,
    mut refresh: impl FnMut(&str),
) -> Result<(), String> {
    for root in indexed_project_roots(app)? {
        if !watched.contains(&root) {
            refresh(&root);
        }
    }
    Ok(())
}

/// Polling and filesystem events use the same per-root importer and retry policy.
/// Returns false when the project was not scanned and has to be refreshed again soon.
pub(super) fn refresh_local_project(app: &AppCore, root: &str) -> bool {
    if !Path::new(&root).is_dir() {
        return false;
    }
    if let Ok(log) = semantic(app, "latest_index_log", json!({"project_root": root})) {
        // A PZ import restores the structure from the archive; demo trees
        // hold only `.lv/graph.pz` on disk, so a rescan would wipe it.
        // A failed log read keeps the existing rescan behaviour.
        if log["index_log"]["plugin_id"] == PZ_IMPORTER_PLUGIN_ID {
            return true;
        }
    }
    match import_project(
        app,
        ImportInput {
            folder_path: root.to_owned(),
            project_root: Some(root.to_owned()),
            replace_paths: None,
            source: None,
        },
        true,
    ) {
        Ok(result) => !result.is_null(),
        Err(response) => {
            tracing::error!(event = "project_refresh_failed", project_root = root,
                error = %String::from_utf8_lossy(response.buffered_bytes().unwrap_or_default()));
            false
        }
    }
}

pub(crate) fn project_import_response(app: &AppCore, request: &HttpRequest) -> HttpResponse {
    if crate::plugin::mcp_http_bridge::is_authenticated_bridge_request(app, request).is_err() {
        return error_response(
            "401 Unauthorized",
            "invalid or missing runtime bridge credential",
        );
    }
    let input = match serde_json::from_slice::<ImportInput>(&request.body) {
        Ok(input) => input,
        Err(error) => {
            return error_response(
                "400 Bad Request",
                format!(
                    "invalid request body; expected object `{{folderPath, projectRoot?, replacePaths?}}`: {error}"
                ),
            );
        }
    };
    match input.source.as_deref() {
        None | Some("folder") => match app
            .plugin_host_services
            .project_import_service()
            .import_native_request(
                serde_json::from_slice(&request.body).unwrap_or(Value::Null),
                app,
            ) {
            Ok(response) => json_response("200 OK", response),
            Err(response) => response,
        },
        Some("pz") => match import_pz(app, input) {
            Ok(response) => json_response("200 OK", response),
            Err(response) => response,
        },
        Some(other) => error_response(
            "400 Bad Request",
            format!("invalid import source `{other}`; expected \"folder\" or \"pz\""),
        ),
    }
}

fn import_project(
    app: &AppCore,
    input: ImportInput,
    existing_only: bool,
) -> Result<Value, HttpResponse> {
    app.plugin_host_services
        .project_import_service()
        .import_native(input, app, existing_only)
}

/// Imports one project from its `.lv/graph.pz` snapshot archive. The archive
/// is the only on-disk content of demo projects, so the import restores the
/// structure through `ImportPzSnapshot` instead of a disk scan; the refresh
/// poller skips these projects (see [`refresh_local_projects`]).
fn import_pz(app: &AppCore, input: ImportInput) -> Result<Value, HttpResponse> {
    let folder = canonical_root(&input.folder_path)?;
    let root = input
        .project_root
        .clone()
        .unwrap_or_else(|| folder.to_string_lossy().into_owned());
    app.plugin_host_services
        .project_import_service()
        .with_project_imports_stopped(&root, || Ok(import_stopped_pz(app, input)))
        .map_err(|error| error_response("500 Internal Server Error", error))?
}

fn import_stopped_pz(app: &AppCore, input: ImportInput) -> Result<Value, HttpResponse> {
    let started_at = Utc::now().to_rfc3339();
    let root = canonical_root(&input.folder_path)?;
    let project_root = input
        .project_root
        .unwrap_or_else(|| root.to_string_lossy().into_owned());
    let input_path = root.join(".lv").join("graph.pz");
    if !input_path.is_file() {
        return Err(error_response(
            "404 Not Found",
            format!(
                "project has no linked snapshot at {}; expected .lv/graph.pz",
                input_path.to_string_lossy()
            ),
        ));
    }

    // Serialize with disk imports and the refresh poller, and drop any
    // retained scan session so a later disk rescan starts from scratch.
    let mut sessions = app.project_import_sessions.lock().map_err(|_| {
        error_response(
            "500 Internal Server Error",
            "project import sessions poisoned; expected available importer",
        )
    })?;
    sessions.remove(&(root.clone(), project_root.clone()));

    let job_id = format!("app-pz-import-{}", Utc::now().timestamp_millis());
    // Best-effort start marker so the UI can observe an in-flight import.
    let _ = record_index_log(
        app,
        json!({
            "provider_instance_id": PROVIDER_INSTANCE_ID,
            "plugin_id": PZ_IMPORTER_PLUGIN_ID,
            "project_root": project_root,
            "index_log_id": job_id,
            "status": "running",
            "metrics": {
                "elementsUpserted": 0,
                "relationshipsUpserted": 0,
                "elementsMarkedInactive": 0,
                "artifactsImported": 0,
                "artifactsKept": 0,
            },
            "started_at": started_at,
        }),
    );

    let result = match app.semantic.execute(
        SemanticOperation::ImportPzSnapshot {
            project_root: project_root.clone(),
            input_path: input_path.to_string_lossy().into_owned(),
        },
        &InvocationControl::sixty_seconds(),
    ) {
        Ok(SemanticResult::PzImport(result)) => result,
        Ok(other) => {
            return Err(error_response(
                "500 Internal Server Error",
                format!("project import failed: unexpected PZ import result {other:?}"),
            ));
        }
        Err(error) => {
            // Best-effort terminal state record; DB Core left the project unchanged.
            let _ = record_index_log(
                app,
                json!({
                    "provider_instance_id": PROVIDER_INSTANCE_ID,
                    "plugin_id": PZ_IMPORTER_PLUGIN_ID,
                    "project_root": project_root,
                    "index_log_id": job_id,
                    "status": "failed",
                    "metrics": {},
                    "error": error.to_string(),
                    "started_at": started_at,
                    "completed_at": Utc::now().to_rfc3339(),
                }),
            );
            return Err(error_response(
                "500 Internal Server Error",
                format!("project import failed: {error}"),
            ));
        }
    };
    let structure = &result.structure;

    record_index_log(
        app,
        json!({
            "provider_instance_id": PROVIDER_INSTANCE_ID,
            "plugin_id": PZ_IMPORTER_PLUGIN_ID,
            "project_root": project_root,
            "index_log_id": job_id,
            "status": "completed",
            "metrics": {
                "elementsUpserted": structure.elements_upserted,
                "relationshipsUpserted": structure.relationships_upserted,
                "elementsMarkedInactive": structure.elements_marked_inactive,
                "artifactsImported": result.artifacts_imported,
                "artifactsKept": result.artifacts_kept,
            },
            "started_at": started_at,
            "completed_at": Utc::now().to_rfc3339(),
        }),
    )
    .map_err(|error| {
        error_response(
            "500 Internal Server Error",
            format!("project import published but the completion log failed: {error}"),
        )
    })?;

    let mut response = finished(
        &project_root,
        0,
        structure.elements_upserted,
        structure.relationships_upserted,
        Vec::new(),
        &started_at,
    );
    let object = response
        .as_object_mut()
        .expect("import result is an object");
    object.insert("source".into(), json!("pz"));
    object.insert("artifactsImported".into(), json!(result.artifacts_imported));
    object.insert("artifactsKept".into(), json!(result.artifacts_kept));
    Ok(response)
}

/// Invokes one `builtin.semantic` MCP export through the app's plugin
/// endpoints (in-process dispatch into the compiled plugin, no HTTP hop).
fn semantic(app: &AppCore, export_id: &str, input: Value) -> Result<Value, String> {
    let response = app
        .plugin_endpoints()
        .invoke_plugin_mcp_tool(PluginInvocationRequest {
            tool_name: format!("app_plugin.{SEMANTIC_PLUGIN_ID}.{export_id}"),
            arguments: input,
        })
        .map_err(|error| format!("builtin.semantic/{export_id} unavailable: {error}"))?;
    match response.status {
        PluginInvocationStatus::Completed | PluginInvocationStatus::Accepted => Ok(response.output),
        PluginInvocationStatus::Failed => Err(format!(
            "builtin.semantic/{export_id} failed: {}",
            response.output
        )),
    }
}

#[cfg(test)]
fn project_is_indexed(app: &AppCore, project_root: &str) -> Result<bool, HttpResponse> {
    app.plugin_host_services
        .project_import_service()
        .project_is_indexed(project_root, &InvocationControl::sixty_seconds())
}

fn record_index_log(app: &AppCore, entry: Value) -> Result<Value, String> {
    semantic(app, RECORD_INDEX_LOG_EXPORT_ID, entry)
}

#[cfg(test)]
mod shared_service_tests;
#[cfg(test)]
mod tests;
