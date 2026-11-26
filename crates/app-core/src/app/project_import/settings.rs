//! Owns the per-project indexing preference in the existing persistent settings table.
//! The authenticated UI route and refresh driver share `project_settings`; storage stays private.
use super::*;
use lumvise_db_core::{RelationalOperation, RelationalPersistence, RelationalResult};
use serde::{Deserialize, Serialize};

const WATCH_SCOPE: &str = "project-watch-files";
pub(crate) const ENDPOINT: &str = "/api/settings/project-indexing";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ProjectWatchSettings {
    pub project_root: String,
    pub watch_files: bool,
}

pub(super) fn project_settings(app: &AppCore) -> Result<Vec<ProjectWatchSettings>, String> {
    indexed_project_roots(app)?
        .into_iter()
        .filter(|root| Path::new(root).is_absolute())
        .map(|root| {
            Ok(ProjectWatchSettings {
                watch_files: read_watch_files(app.relational.as_ref(), &root)?,
                project_root: root,
            })
        })
        .collect()
}

fn read_watch_files(relational: &dyn RelationalPersistence, root: &str) -> Result<bool, String> {
    let result = relational
        .execute(
            RelationalOperation::GetPersistentSetting {
                scope: WATCH_SCOPE.into(),
                key: root.into(),
            },
            &InvocationControl::sixty_seconds(),
        )
        .map_err(|error| error.to_string())?;
    let RelationalResult::PersistentSetting(record) = result else {
        return Err(format!(
            "watch setting {result:?}; expected PersistentSetting"
        ));
    };
    let Some(record) = record else {
        return Ok(false);
    };
    record.value.as_bool().ok_or_else(|| {
        format!(
            "watch setting for {root:?}: {}; expected boolean",
            record.value
        )
    })
}

fn save_watch_files(app: &AppCore, input: ProjectWatchSettings) -> Result<(), String> {
    if !indexed_project_roots(app)?.contains(&input.project_root)
        || !Path::new(&input.project_root).is_absolute()
    {
        return Err(format!(
            "project {:?}; expected an indexed local project root",
            input.project_root
        ));
    }
    let result = app
        .relational
        .execute(
            RelationalOperation::SetPersistentSetting {
                scope: WATCH_SCOPE.into(),
                key: input.project_root,
                value: json!(input.watch_files),
            },
            &InvocationControl::sixty_seconds(),
        )
        .map_err(|error| error.to_string())?;
    match result {
        RelationalResult::PersistentSettingUpdated(_) => Ok(()),
        other => Err(format!(
            "watch setting {other:?}; expected PersistentSettingUpdated"
        )),
    }
}

pub(crate) fn response(app: &AppCore, request: &HttpRequest) -> HttpResponse {
    if crate::plugin::mcp_http_bridge::is_authenticated_bridge_request(app, request).is_err() {
        return error_response(
            "401 Unauthorized",
            "invalid or missing runtime bridge credential",
        );
    }
    match settings_request(app, request) {
        Ok(projects) => json_response("200 OK", json!({"projects": projects})),
        Err(error) => error_response("400 Bad Request", error),
    }
}

fn settings_request(
    app: &AppCore,
    request: &HttpRequest,
) -> Result<Vec<ProjectWatchSettings>, String> {
    if request.method == "POST" {
        let input = serde_json::from_slice(&request.body).map_err(|error| format!(
            "watch settings {:?}; expected {{projectRoot: string, watchFiles: boolean}}: {error}",
            String::from_utf8_lossy(&request.body)
        ))?;
        save_watch_files(app, input)?;
    } else if request.method != "GET" {
        return Err(format!(
            "watch settings method {:?}; expected GET or POST",
            request.method
        ));
    }
    project_settings(app)
}
