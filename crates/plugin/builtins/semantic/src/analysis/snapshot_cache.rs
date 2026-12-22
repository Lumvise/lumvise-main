//! Owns process-local analysis snapshots. Call `load`; cache entries and eviction stay internal.
use super::Snapshot;
use crate::storage;
use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

#[cfg(test)]
mod tests;

const MAX_CACHED_PROJECTS: usize = 2;
const MAX_SNAPSHOT_LOAD_RETRIES: usize = 2;
static SNAPSHOTS: Mutex<SnapshotCache> = Mutex::new(SnapshotCache {
    entries: VecDeque::new(),
});

struct SnapshotCache {
    entries: VecDeque<CachedProject>,
}

struct CachedProject {
    project_root: String,
    commit_version: i64,
    // Preserve existing live search and coherent published reads without mixing their records.
    snapshots: [Option<Arc<Snapshot>>; 2],
}

impl CachedProject {
    fn load(
        &mut self,
        live_search: bool,
        context: &mut PluginContext<'_>,
    ) -> Result<Arc<Snapshot>, PluginError> {
        if let Some(snapshot) = &self.snapshots[usize::from(live_search)] {
            return Ok(Arc::clone(snapshot));
        }
        let snapshot = Arc::new(read_stable_snapshot(
            &self.project_root,
            live_search,
            context,
        )?);
        if self.commit_version != snapshot.commit_version {
            self.snapshots = [None, None];
            self.commit_version = snapshot.commit_version;
        }
        self.snapshots[usize::from(live_search)] = Some(Arc::clone(&snapshot));
        Ok(snapshot)
    }
}

/// Reuses a full project view only at the host's current publication watermark.
/// For example, `load("/project", false, context)` loads a published analysis view.
pub(super) fn load(
    project_root: &str,
    live_search: bool,
    context: &mut PluginContext<'_>,
) -> Result<Arc<Snapshot>, PluginError> {
    // Keep the revision check and load under one lock so concurrent misses share one load.
    let mut cache = SNAPSHOTS.lock().map_err(|error| {
        PluginError::new(
            "analysis_cache_unavailable",
            format!("snapshot cache `{error}`; expected unpoisoned mutex"),
            true,
        )
    })?;
    cache.load(project_root, live_search, context)
}

impl SnapshotCache {
    fn load(
        &mut self,
        project_root: &str,
        live_search: bool,
        context: &mut PluginContext<'_>,
    ) -> Result<Arc<Snapshot>, PluginError> {
        let revision = storage::semantic_revision(context, project_root)?;
        let mut project = self.take_project(project_root, revision);
        let snapshot = project.load(live_search, context)?;
        self.remember(project);
        Ok(snapshot)
    }

    fn take_project(&mut self, project_root: &str, revision: i64) -> CachedProject {
        self.entries.retain(|project| {
            project.project_root != project_root || project.commit_version == revision
        });
        let position = self
            .entries
            .iter()
            .position(|project| project.project_root == project_root);
        position
            .and_then(|index| self.entries.remove(index))
            .unwrap_or_else(|| CachedProject {
                project_root: project_root.to_owned(),
                commit_version: revision,
                snapshots: [None, None],
            })
    }

    fn remember(&mut self, project: CachedProject) {
        self.entries.push_back(project);
        while self.entries.len() > MAX_CACHED_PROJECTS {
            self.entries.pop_front();
        }
    }
}

fn read_stable_snapshot(
    project_root: &str,
    live_search: bool,
    context: &mut PluginContext<'_>,
) -> Result<Snapshot, PluginError> {
    let mut remaining = MAX_SNAPSHOT_LOAD_RETRIES;
    loop {
        match read_current(project_root, live_search, context) {
            Err(error) if error.code == "analysis_snapshot_changed" && remaining > 0 => {
                remaining -= 1;
            }
            result => return result,
        }
    }
}

fn read_current(
    project_root: &str,
    live_search: bool,
    context: &mut PluginContext<'_>,
) -> Result<Snapshot, PluginError> {
    let mut snapshot: Snapshot = if live_search {
        storage::search_project_structure(context, project_root)?
    } else {
        storage::project_snapshot(
            context,
            &json!({"project_root":project_root}),
            Some("code_intelligence"),
        )?
    };
    // Live search promises current entries, not one frozen publication. Any project's commit moves
    // the watermark, so retrying here reloaded the whole project until the deadline during imports.
    // The next search still notices the newer watermark and reloads.
    if !live_search {
        validate_publication(&snapshot, project_root, context)?;
    }
    retain_active(&mut snapshot);
    Ok(snapshot)
}

fn validate_publication(
    snapshot: &Snapshot,
    project_root: &str,
    context: &mut PluginContext<'_>,
) -> Result<(), PluginError> {
    let revision = storage::semantic_revision(context, project_root)?;
    if snapshot.project_root != project_root || snapshot.commit_version != revision {
        return Err(PluginError::new(
            "analysis_snapshot_changed",
            format!(
                "snapshot `{}` at revision {}; expected project `{project_root}` at current commit_version {revision}; retry analysis",
                snapshot.project_root, snapshot.commit_version
            ),
            true,
        ));
    }
    Ok(())
}

fn retain_active(snapshot: &mut Snapshot) {
    snapshot.elements.retain(|element| {
        element
            .lifecycle
            .as_deref()
            .is_none_or(|value| value == "active")
    });
    snapshot.relationships.retain(|edge| {
        edge.lifecycle
            .as_deref()
            .is_none_or(|value| value == "active")
    });
}
