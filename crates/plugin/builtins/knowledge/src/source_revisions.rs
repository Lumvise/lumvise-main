//! Read-only source-family choices for Knowledge workflows; write bases remain untouched.
use lumvise_contracts::{
    KnowledgeDocument, KnowledgeDocumentReference, SemanticRecordKind, SemanticRecordRef,
};
use lumvise_plugin_sdk::{PluginContext, PluginError};
use lumvise_semantic_revisions::SemanticRevisionRemap;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};

const MAX_READ_VIEW_RETRIES: usize = 3;

/// Recaptures only interrupted read views; callers must keep writes outside this scope.
/// Example: `read_view(context, |context| load_snapshot_and_families(context))`.
pub(crate) fn read_view<T>(
    context: &mut PluginContext<'_>,
    mut read: impl FnMut(&mut PluginContext<'_>) -> Result<T, PluginError>,
) -> Result<T, PluginError> {
    let mut remaining = MAX_READ_VIEW_RETRIES;
    loop {
        let mut error = match read(context) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if !stale_read_view(&error) {
            return Err(error);
        }
        if remaining == 0 {
            error.retryable = true;
            return Err(error);
        }
        remaining -= 1;
    }
}

fn stale_read_view(error: &PluginError) -> bool {
    error.code == "knowledge_read_conflict"
        || error.code == "host_capability_execution_failed"
            && error
                .message
                .starts_with("storage.semantic operation failed: invalid value ")
            && error
                .message
                .contains("; expected the captured read commit Some(")
            && error
                .message
                .ends_with("); reload the read view without changing a write base")
}

/// Filesystem producer IDs follow the working family; exact revisions keep their historical body.
/// Example: `read_element(context, "filesystem:repo:src/lib.rs:function:run:")` reads current lines.
pub(crate) fn read_element(
    context: &mut PluginContext<'_>,
    id: &str,
) -> Result<serde_json::Value, PluginError> {
    let element = crate::storage::required_semantic_element(context, id)?;
    if !id.starts_with("filesystem:") {
        return Ok(element);
    }
    let root = crate::required_input(&element, "project_root")?;
    let sources = SelectedSources::load(context, &root, BTreeSet::from([id.to_owned()]), None)?;
    let selected = sources.resolve(id).ok_or_else(|| PluginError::new(
        "semantic_element_not_found",
        format!("semantic element `{id}` has no selected revision in `{root}`; expected a published working source"),
        false,
    ))?;
    crate::storage::required_semantic_element(context, selected)
}

/// Adds the selected revision of each element, where current notes are attached. An element
/// without one (removed, or never revision-managed) keeps only its own ID.
/// Example: `with_selected_revisions(context, &ids, Some(root))` before an owner lookup.
pub(crate) fn with_selected_revisions(
    context: &mut PluginContext<'_>,
    ids: &HashSet<String>,
    project_root: Option<&str>,
) -> Result<HashSet<String>, PluginError> {
    let mut projects = BTreeMap::<String, BTreeSet<String>>::new();
    if let Some(root) = project_root {
        for element in crate::storage::elements_by_ids(context, root, ids)? {
            projects
                .entry(root.to_owned())
                .or_default()
                .insert(element.semantic_element_id);
        }
    } else {
        for id in ids {
            if let Some(element) = crate::storage::semantic_element(context, id)? {
                projects
                    .entry(crate::required_input(&element, "project_root")?)
                    .or_default()
                    .insert(id.clone());
            }
        }
    }
    let mut owners = ids.clone();
    for (root, requested) in projects {
        let sources = SelectedSources::load(context, &root, requested, None)?;
        owners.extend(sources.remaps.into_values());
    }
    Ok(owners)
}

#[derive(Default)]
pub(crate) struct SelectedSources {
    requested: BTreeSet<String>,
    remaps: BTreeMap<String, String>,
}

impl SelectedSources {
    pub(crate) fn load(
        context: &mut PluginContext<'_>,
        root: &str,
        requested: BTreeSet<String>,
        commit: Option<i64>,
    ) -> Result<Self, PluginError> {
        if requested.is_empty() {
            return Ok(Self::default());
        }
        let records = requested
            .iter()
            .map(SemanticRecordRef::element)
            .collect::<Vec<_>>();
        let output = context.host_call("storage.semantic", json!({"operation":"revision_families", "query":{
            "project_root":root, "selection_id":"working", "expected_commit_version":commit, "records":records}}))?;
        let remaps: Vec<SemanticRevisionRemap> =
            crate::parse(output["remaps"].clone(), "explicit source-family remaps")?;
        let mut selected = Self {
            requested,
            remaps: BTreeMap::new(),
        };
        for remap in remaps {
            selected.include(remap)?;
        }
        Ok(selected)
    }

    pub(crate) fn for_documents(
        context: &mut PluginContext<'_>,
        root: &str,
        documents: &[KnowledgeDocument],
    ) -> Result<Self, PluginError> {
        Self::load(context, root, document_source_ids(documents), None)
    }

    pub(crate) fn resolve<'a>(&'a self, id: &'a str) -> Option<&'a str> {
        match self.remaps.get(id) {
            Some(selected) => Some(selected),
            None if !self.requested.contains(id) => Some(id),
            None => None,
        }
    }

    pub(crate) fn matches(&self, previous: &str, selected: &str) -> bool {
        self.resolve(previous) == Some(selected)
    }

    fn include(&mut self, remap: SemanticRevisionRemap) -> Result<(), PluginError> {
        if remap.incoming.kind != SemanticRecordKind::Element
            || remap.accepted.kind != SemanticRecordKind::Element
            || !self.requested.contains(&remap.incoming.record_id)
            || remap.accepted.record_id.trim().is_empty()
            || self.remaps.contains_key(&remap.incoming.record_id)
        {
            return Err(PluginError::new(
                "invalid_source_family_read",
                format!(
                    "invalid source remap `{remap:?}`; expected one selected element for each requested source"
                ),
                false,
            ));
        }
        self.remaps
            .insert(remap.incoming.record_id, remap.accepted.record_id);
        Ok(())
    }
}

pub(crate) fn document_source_ids(documents: &[KnowledgeDocument]) -> BTreeSet<String> {
    documents
        .iter()
        .flat_map(|document| {
            document
                .references
                .iter()
                .filter_map(|reference| match reference {
                    KnowledgeDocumentReference::SemanticElement {
                        semantic_element_id,
                    } => Some(semantic_element_id.as_str()),
                    _ => None,
                })
                .chain(
                    [
                        document.metadata["generation"]["source_element_id"].as_str(),
                        document.metadata["provenance"]["semantic_element_id"].as_str(),
                        document.metadata["nucleus"]["target_element_id"].as_str(),
                    ]
                    .into_iter()
                    .flatten(),
                )
        })
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
#[path = "source_revisions/tests.rs"]
mod tests;
