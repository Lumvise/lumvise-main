//! Graph uploads report their steps; the activity stream owns delivery.
use super::*;

impl WorkspaceActivity {
    /// Starts the activity of one upload from an indexed root and returns its handle, e.g. `activity.upload_started("/work/math")`.
    pub(crate) fn upload_started(&self, root: &str) -> String {
        let folder = std::path::Path::new(root)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Project");
        let id = format!("upload-{}", uuid::Uuid::new_v4());
        self.record(ActivityEntry {
            id: id.clone(),
            project_root: Some(root.into()),
            title: format!("Uploading {folder} online"),
            kind: ActivityKind::Upload,
            status: ActivityStatus::Running,
            semantic_element_id: None,
            document_id: None,
            detail: None,
            progress: None,
        });
        id
    }

    /// Shows steps once the total is known. The shown ratio never falls, and only the finish reads 100%.
    /// Example: `activity.upload_progress(&upload, 4, Some(10))`.
    pub(crate) fn upload_progress(&self, upload: &str, completed: u64, total: Option<u64>) {
        let Some(total) = total.and_then(|total| usize::try_from(total).ok()) else {
            return;
        };
        let Ok(completed) = usize::try_from(completed) else {
            return;
        };
        let next = ActivityProgress { completed, total };
        let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
        let Some(entry) = state
            .entries
            .iter_mut()
            .find(|entry| is_running_upload(entry, upload))
        else {
            return;
        };
        // A re-estimated total can lower the ratio; the shown step holds until real progress passes it.
        if completed >= total
            || entry
                .progress
                .as_ref()
                .is_some_and(|shown| completed * shown.total < shown.completed * total)
            || entry.progress.as_ref() == Some(&next)
        {
            return;
        }
        entry.progress = Some(next);
        self.publish(&mut state);
    }

    /// Ends one upload: success names the files left out, failure keeps its error.
    /// Example: `activity.upload_finished(&upload, Err("Upload failed".into()))`.
    pub(crate) fn upload_finished(&self, upload: &str, outcome: Result<Vec<String>, String>) {
        match outcome {
            Ok(left_out) => {
                self.update(
                    upload,
                    ActivityStatus::Succeeded,
                    left_out_notice(&left_out),
                );
            }
            Err(error) => self.update(upload, ActivityStatus::Failed, Some(error)),
        }
    }
}

fn is_running_upload(entry: &ActivityEntry, upload: &str) -> bool {
    entry.id == upload && entry.kind == ActivityKind::Upload && !entry.status.is_terminal()
}

/// The panel's notice, shown in the bar when the panel is closed, e.g. "… project: a.bin and 2 more."
fn left_out_notice(paths: &[String]) -> Option<String> {
    if paths.is_empty() {
        return None;
    }
    let shown = paths.len().min(10);
    let more = if paths.len() > shown {
        format!(" and {} more", paths.len() - shown)
    } else {
        String::new()
    };
    Some(format!(
        "Left out because they are too large for an online project: {}{more}.",
        paths[..shown].join(", ")
    ))
}
