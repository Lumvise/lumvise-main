//! Owns process-local analysis snapshots. Call `load`; cache entries and eviction stay internal.
use super::Snapshot;
use crate::storage;
use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};

#[cfg(test)]
mod tests;

const MAX_CACHED_PROJECTS: usize = 2;
static SNAPSHOTS: SnapshotCache = SnapshotCache {
    projects: Mutex::new(VecDeque::new()),
};

struct SnapshotCache {
    // Least recently used first. A project's own lock covers its load, so other projects do not wait.
    projects: Mutex<VecDeque<(String, Arc<Mutex<CachedProject>>)>>,
}

#[derive(Default)]
struct CachedProject {
    // Preserve existing live search and coherent published reads without mixing their records.
    snapshots: [Option<Arc<Snapshot>>; 2],
}

impl CachedProject {
    fn load(
        &mut self,
        project_root: &str,
        live_search: bool,
        context: &mut PluginContext<'_>,
    ) -> Result<Arc<Snapshot>, PluginError> {
        let unchanged_since = storage::project_structure_revision(context, project_root)?;
        for cached in &mut self.snapshots {
            cached.take_if(|snapshot| snapshot.commit_version < unchanged_since);
        }
        if let Some(snapshot) = &self.snapshots[usize::from(live_search)] {
            return Ok(Arc::clone(snapshot));
        }
        let snapshot = Arc::new(read_current(project_root, live_search, context)?);
        self.snapshots[usize::from(live_search)] = Some(Arc::clone(&snapshot));
        Ok(snapshot)
    }
}

/// Reuses a full project view until a commit changes this project's elements or relationships.
/// For example, `load("/project", false, context)` loads a published analysis view.
pub(super) fn load(
    project_root: &str,
    live_search: bool,
    context: &mut PluginContext<'_>,
) -> Result<Arc<Snapshot>, PluginError> {
    SNAPSHOTS.load(project_root, live_search, context)
}

impl SnapshotCache {
    fn load(
        &self,
        project_root: &str,
        live_search: bool,
        context: &mut PluginContext<'_>,
    ) -> Result<Arc<Snapshot>, PluginError> {
        let project = self.project(project_root)?;
        // Keep the revision check and load under one lock so concurrent misses share one load.
        lock(&project)?.load(project_root, live_search, context)
    }

    fn project(&self, project_root: &str) -> Result<Arc<Mutex<CachedProject>>, PluginError> {
        let mut projects = lock(&self.projects)?;
        let position = projects.iter().position(|(root, _)| root == project_root);
        let entry = position
            .and_then(|index| projects.remove(index))
            .unwrap_or_else(|| (project_root.to_owned(), Arc::default()));
        let project = Arc::clone(&entry.1);
        projects.push_back(entry);
        while projects.len() > MAX_CACHED_PROJECTS {
            projects.pop_front();
        }
        Ok(project)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, PluginError> {
    mutex.lock().map_err(|error| {
        PluginError::new(
            "analysis_cache_unavailable",
            format!("snapshot cache `{error}`; expected unpoisoned mutex"),
            true,
        )
    })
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
    // The snapshot may be older than the newest commit. Retrying here reloaded the whole project
    // until the deadline during imports. The next call still notices a change and reloads.
    if !live_search && snapshot.project_root != project_root {
        return Err(PluginError::new(
            "analysis_snapshot_changed",
            format!(
                "snapshot `{}` at revision {}; expected project `{project_root}`; retry analysis",
                snapshot.project_root, snapshot.commit_version
            ),
            true,
        ));
    }
    retain_active(&mut snapshot);
    Ok(snapshot)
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
