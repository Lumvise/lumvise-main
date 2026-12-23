//! Removes a workspace project through the standing semantic lifecycle.
//!
//! The authenticated app route is the only entrypoint. Import coordination and
//! graph cleanup stay here; renderers never access persistence internals. Source
//! files and the database's change history are intentionally retained; a person can delete
//! that history afterwards through `removed_projects`.

use lumvise_db_core::{
    ProjectSnapshotScope, SemanticOperation, SemanticRecordKind, SemanticResult,
    SemanticRevisionPublicationOutcome, SemanticRevisionSelectionState,
    SemanticRevisionSelectionUpdate,
};
use lumvise_resource_routing::InvocationControl;
use serde::{Deserialize, Serialize};

use super::mcp_http::{HttpRequest, HttpResponse, error_response, json_response};
use crate::AppCore;
use crate::index_publication::{PRODUCER_PREFIX, forget_checkout};

pub(crate) const PROJECT_REMOVAL_ENDPOINT: &str = "/api/project-removal";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProjectRemovalInput {
    project_root: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ProjectRemovalResult {
    project_root: String,
    removed_elements: usize,
    removed_artifacts: usize,
}

/// Removes the named graph. Example body: `{"projectRoot":"/projects/demo"}`.
pub(crate) fn project_removal_response(app: &AppCore, request: &HttpRequest) -> HttpResponse {
    if crate::plugin::mcp_http_bridge::is_authenticated_bridge_request(app, request).is_err() {
        return error_response(
            "401 Unauthorized",
            "invalid or missing runtime bridge credential",
        );
    }
    let input = match removal_input(&request.body) {
        Ok(input) => input,
        Err(message) => return error_response("400 Bad Request", message),
    };
    match remove_project_graph(app, &input.project_root) {
        Ok(result) => json_response("200 OK", serde_json::json!(result)),
        Err(message) => error_response("500 Internal Server Error", message),
    }
}

fn removal_input(body: &[u8]) -> Result<ProjectRemovalInput, String> {
    let input: ProjectRemovalInput = serde_json::from_slice(body).map_err(|error| {
        format!("invalid project removal body; expected {{projectRoot: non-empty string}}: {error}")
    })?;
    if input.project_root.trim().is_empty() {
        return Err(format!(
            "invalid projectRoot `{}`; expected non-empty project root",
            input.project_root
        ));
    }
    if lumvise_contracts::is_knowledge_space_root(&input.project_root) {
        return Err(format!(
            "invalid projectRoot `{}`; expected a source project, not a private document space",
            input.project_root
        ));
    }
    if input.project_root.starts_with("lumvise://projects/") {
        return Err(format!(
            "invalid projectRoot `{}`; expected a local project, not one shared online",
            input.project_root
        ));
    }
    Ok(input)
}

fn remove_project_graph(app: &AppCore, project_root: &str) -> Result<ProjectRemovalResult, String> {
    app.plugin_host_services
        .project_import_service()
        .with_project_imports_stopped(project_root, || remove_stopped_project(app, project_root))
}

fn remove_stopped_project(
    app: &AppCore,
    project_root: &str,
) -> Result<ProjectRemovalResult, String> {
    let mut sessions = app
        .project_import_sessions
        .lock()
        .map_err(|_| "project import sessions poisoned; expected available importer".to_owned())?;
    // Clear acknowledgements even after a partial failure, so explicit re-import
    // always publishes a fresh scan instead of accepting the removed snapshot.
    sessions.retain(|(_, imported_root), _| imported_root != project_root);
    let cancel_jobs = || {
        app.project_execution()
            .cancel_project(project_root)
            .map_err(|error| error.to_string())
    };
    let (removed_elements, removed_artifacts) = match deselect_revisions(app, project_root)? {
        Some(removed) => {
            cancel_jobs()?;
            removed
        }
        None => {
            let control = InvocationControl::sixty_seconds();
            let removed_elements = deactivate_project(app, project_root, &control)?;
            cancel_jobs()?;
            let removed_artifacts = remove_project_artifacts(app, project_root, &control)?;
            (removed_elements, removed_artifacts)
        }
    };
    Ok(ProjectRemovalResult {
        project_root: project_root.to_owned(),
        removed_elements,
        removed_artifacts,
    })
}

/// Empties every selection of a project with revisions; its records stay as history.
/// Returns how many elements and artifacts were visible, or `None` without revisions.
fn deselect_revisions(app: &AppCore, project_root: &str) -> Result<Option<(usize, usize)>, String> {
    let execute = |operation| {
        app.semantic
            .execute(operation, &InvocationControl::sixty_seconds())
            .map_err(|error| error.to_string())
    };
    let state = match execute(SemanticOperation::RevisionHistory {
        project_root: project_root.to_owned(),
    })? {
        SemanticResult::RevisionHistory(state) => state,
        other => {
            return Err(format!(
                "invalid project history result `{other:?}`; expected RevisionHistory"
            ));
        }
    };
    // Without an accepted publication the state is only derived from the current graph.
    if state.accepted_operations.is_empty() {
        return Ok(None);
    }
    let removed = |kind: SemanticRecordKind| {
        state.selection("working").map_or(0, |head| {
            head.records
                .iter()
                .filter(|record| record.kind == kind)
                .count()
        })
    };
    let empty = |head: &SemanticRevisionSelectionState| -> Result<(), String> {
        let selection = &head.selection;
        if head.records.is_empty() {
            return Ok(());
        }
        let update = SemanticRevisionSelectionUpdate {
            operation_id: format!("project-removal:{}", uuid::Uuid::new_v4()),
            project_root: project_root.to_owned(),
            project_id: state.project_id.clone(),
            selection_id: selection.selection_id.clone(),
            source_context: selection.source_context.clone(),
            expected_generation: selection.generation,
            artifact_edits: Default::default(),
            mode: selection.mode,
            records: Vec::new(),
            connection_ids: Vec::new(),
            source_anchor: None,
        };
        match execute(SemanticOperation::SelectRevisions(update))? {
            SemanticResult::RevisionPublication(SemanticRevisionPublicationOutcome::Accepted(
                _,
            )) => Ok(()),
            other => Err(format!(
                "project changed during removal: `{other:?}`; expected an accepted selection, try again"
            )),
        }
    };
    // An import publishes only what differs from its checkout's pin and saved file list.
    // Left as they are, a removed project would stay empty when it is imported again.
    for head in &state.selections {
        let pin = &head.selection.selection_id;
        if pin.starts_with(PRODUCER_PREFIX) {
            empty(head)?;
            forget_checkout(app.relational.clone(), pin).map_err(|error| error.to_string())?;
        }
    }
    // Last, so an interrupted removal leaves the project listed and can be repeated.
    if let Some(working) = state.selection("working") {
        empty(working)?;
    }
    Ok(Some((
        removed(SemanticRecordKind::Element),
        removed(SemanticRecordKind::Artifact),
    )))
}

fn deactivate_project(
    app: &AppCore,
    project_root: &str,
    control: &InvocationControl,
) -> Result<usize, String> {
    let removed_elements = active_project_elements(app, project_root, control)?;
    if removed_elements == 0 {
        return Ok(0);
    }
    // One authoritative empty snapshot removes the live graph in one publication.
    // Inactive owners also reject late artifact writes from background workers.
    let operation = SemanticOperation::SyncStructure {
        project_root: project_root.to_owned(),
        elements: Vec::new(),
        relationships: Vec::new(),
    };
    match app
        .semantic
        .execute(operation, control)
        .map_err(|error| error.to_string())?
    {
        SemanticResult::SyncStructure(_) => Ok(removed_elements),
        other => Err(format!(
            "invalid project deactivation result `{other:?}`; expected SyncStructure"
        )),
    }
}

fn active_project_elements(
    app: &AppCore,
    project_root: &str,
    control: &InvocationControl,
) -> Result<usize, String> {
    let operation = SemanticOperation::ProjectSnapshot {
        scope: ProjectSnapshotScope::ProjectRoot(project_root.to_owned()),
        artifact_namespace: None,
    };
    match app
        .semantic
        .execute(operation, control)
        .map_err(|error| error.to_string())?
    {
        SemanticResult::ProjectSnapshot(snapshot) => Ok(snapshot
            .elements
            .iter()
            .filter(|element| element.lifecycle != "inactive")
            .count()),
        other => Err(format!(
            "invalid project snapshot `{other:?}`; expected ProjectSnapshot"
        )),
    }
}

fn remove_project_artifacts(
    app: &AppCore,
    project_root: &str,
    control: &InvocationControl,
) -> Result<usize, String> {
    let operation = SemanticOperation::ProjectArtifacts {
        project_root: project_root.to_owned(),
        artifact_namespace: None,
    };
    let artifacts = match app
        .semantic
        .execute(operation, control)
        .map_err(|error| error.to_string())?
    {
        SemanticResult::Artifacts(artifacts) => artifacts,
        other => {
            return Err(format!(
                "invalid project artifacts result `{other:?}`; expected Artifacts"
            ));
        }
    };
    let mut removed = 0;
    for artifact in artifacts {
        let operation = SemanticOperation::RemoveArtifact {
            artifact_id: artifact.artifact_id,
        };
        match app
            .semantic
            .execute(operation, control)
            .map_err(|error| error.to_string())?
        {
            SemanticResult::Removed { removed: true } => removed += 1,
            SemanticResult::Removed { removed: false } => {}
            other => {
                return Err(format!(
                    "invalid artifact removal result `{other:?}`; expected Removed"
                ));
            }
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
