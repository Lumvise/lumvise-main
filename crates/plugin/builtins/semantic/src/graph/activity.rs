//! Durable provider lifecycle metadata in Semantic's own plugin storage.
use chrono::Utc;
use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::storage;

const PROVIDER_ACTIVITY: &str = "semantic_graph_providers";

#[cfg(test)]
mod tests;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct ProviderActivity {
    pub registered_at: String,
    pub last_seen_at: String,
}

pub(super) fn read(
    context: &mut PluginContext<'_>,
    root: &str,
) -> Result<Option<ProviderActivity>, PluginError> {
    let key = storage::project_key(root, "provider", &[]);
    if let Some(activity) = storage::get(context, PROVIDER_ACTIVITY, &key)? {
        return Ok(Some(activity));
    }
    // Pre-tracking projects use retained log evidence; absent history stays unknown, never now.
    let logs: Vec<Value> = storage::list(
        context,
        storage::INDEX_LOGS,
        Some(&storage::project_prefix(root, "l")),
    )?;
    Ok(log_activity(&logs))
}

fn log_activity(logs: &[Value]) -> Option<ProviderActivity> {
    Some(ProviderActivity {
        registered_at: logs
            .iter()
            .filter_map(|log| log["created_at"].as_str())
            .min()?
            .into(),
        last_seen_at: logs
            .iter()
            .filter_map(|log| log["updated_at"].as_str())
            .max()?
            .into(),
    })
}

/// Records accepted indexing traffic, preserving the first observed registration.
/// Example: `record(context, "/work/project")` after an accepted ingestion page.
pub(crate) fn record(context: &mut PluginContext<'_>, root: &str) -> Result<(), PluginError> {
    let key = storage::project_key(root, "provider", &[]);
    let saved: Option<Value> = storage::get(context, PROVIDER_ACTIVITY, &key)?;
    let mut activity = read(context, root)?.unwrap_or_else(|| ProviderActivity {
        registered_at: Utc::now().to_rfc3339(),
        last_seen_at: String::new(),
    });
    activity.last_seen_at = activity.last_seen_at.max(Utc::now().to_rfc3339());
    storage::apply_mutations(
        context,
        &[
            storage::require_row_mutation(PROVIDER_ACTIVITY, &key, saved.as_ref()),
            storage::put_mutation(PROVIDER_ACTIVITY, &key, &activity)?,
        ],
    )
}
