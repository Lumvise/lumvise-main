mod base;
mod sources;
pub(crate) use base::observe_index_base;

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{
    models::{
        IndexBatchRequest, IndexLogRequest, LatestIndexLogRequest, SemanticArtifact,
        SemanticElement, SemanticRelationship, SemanticRelationshipInput,
    },
    parse, require_non_empty,
    storage::{self, INDEX_LOGS, INDEX_LOGS_BY_PROVIDER},
};

// shortcut: retain the first 50 failures; add a paged report if users need the full list.
const MAX_INDEX_LOG_FAILURES: usize = 50;

pub(crate) fn ingest(input: Value, context: &mut PluginContext<'_>) -> Result<Value, PluginError> {
    let mut batch: IndexBatchRequest = parse(input, "semantic index batch")?;
    validate_batch(&batch)?;
    if batch.ingestion_job_id.is_none() {
        prepare_single_snapshot(&mut batch)?;
    }
    ingest_snapshot_page(&batch, context)
}

fn prepare_single_snapshot(batch: &mut IndexBatchRequest) -> Result<(), PluginError> {
    let encoded = serde_json::to_vec(batch).map_err(|error| {
        PluginError::new(
            "invalid_semantic_index_batch",
            format!("index batch `{error}`; expected a serializable frozen request"),
            false,
        )
    })?;
    batch.ingestion_job_id = Some(format!("semantic-batch:{:x}", Sha256::digest(encoded)));
    batch.ingestion_page_index = Some(0);
    batch.ingestion_page_count = Some(1);
    Ok(())
}

fn ingest_snapshot_page(
    batch: &IndexBatchRequest,
    context: &mut PluginContext<'_>,
) -> Result<Value, PluginError> {
    let job_id = batch
        .ingestion_job_id
        .as_deref()
        .ok_or_else(|| invalid_snapshot_page(batch))?;
    let page_index = batch
        .ingestion_page_index
        .ok_or_else(|| invalid_snapshot_page(batch))?;
    let page_count = batch
        .ingestion_page_count
        .ok_or_else(|| invalid_snapshot_page(batch))?;
    if page_index == 0 {
        let observation = batch.revision_observation.as_ref().ok_or_else(|| {
            PluginError::new("missing_revision_observation", format!(
                "snapshot `{job_id}` has no revision observation; expected the producer's frozen base before indexing"
            ), false)
        })?;
        storage::begin_project_snapshot(
            context,
            job_id,
            &batch.project_root,
            &batch.provider_instance_id,
            &partition_paths(batch),
            page_count,
            observation,
        )?;
    }
    let elements = incoming_elements(batch);
    let relationships = incoming_relationships_unchecked(batch, &elements);
    let elements = elements.into_values().collect::<Vec<_>>();
    storage::stage_project_snapshot(
        context,
        job_id,
        page_index,
        &elements,
        &relationships,
        &batch.semantic_sources,
        &staged_artifacts(batch),
        &batch.removed_artifact_ids,
    )?;
    let completed = page_index + 1 == page_count;
    let publication = if completed {
        Some(storage::commit_project_snapshot(context, job_id)?)
    } else {
        None
    };
    let accepted = publication
        .as_ref()
        .is_none_or(|result| result["accepted"] == true);
    let mut source_count = 0;
    if let Some(result) = publication.as_ref().filter(|_| accepted) {
        source_count = sources::publish(context, &batch.project_root, result)?;
    }
    if accepted {
        crate::graph::record_activity(context, &batch.project_root)?;
    }
    Ok(json!({
        "accepted": accepted,
        "publication": publication.and_then(|mut result| result.as_object_mut()?.remove("publication")),
        "semantic_sources_upserted": source_count,
        "semantic_elements_upserted": if accepted { elements.len() } else { 0 },
        "semantic_relationships_upserted": if accepted { relationships.len() } else { 0 },
        "semantic_artifacts_upserted": if accepted { batch.semantic_artifacts.len() } else { 0 },
        "semantic_artifacts_removed": if accepted { batch.removed_artifact_ids.len() } else { 0 },
        "ingestion_job_id": job_id,
        "ingestion_status": if !accepted { "failed" } else if completed { "completed" } else { "running" },
        "snapshot_freshness": {
            "status": if !accepted { "failed" } else if completed { "fresh" } else { "running" },
            "latest_completed_snapshot": null,
            "active_ingestion_job_id": if completed { None } else { Some(job_id) }
        }
    }))
}

fn invalid_snapshot_page(batch: &IndexBatchRequest) -> PluginError {
    PluginError::new(
        "invalid_semantic_snapshot_page",
        format!(
            "invalid semantic snapshot metadata job={:?} page={:?} count={:?}; expected all three fields",
            batch.ingestion_job_id, batch.ingestion_page_index, batch.ingestion_page_count
        ),
        false,
    )
}

fn partition_paths(batch: &IndexBatchRequest) -> Vec<String> {
    batch
        .replace_paths
        .iter()
        .chain(batch.removed_paths.iter())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn staged_artifacts(batch: &IndexBatchRequest) -> Vec<crate::models::SemanticArtifactWrite> {
    batch
        .semantic_artifacts
        .iter()
        .map(|item| crate::models::SemanticArtifactWrite {
            artifact: artifact_from_input(item, &batch.project_root),
            media_type: item.media_type.clone(),
        })
        .collect()
}

fn artifact_from_input(
    item: &crate::models::SemanticArtifactInput,
    project_root: &str,
) -> SemanticArtifact {
    SemanticArtifact {
        project_root: project_root.into(),
        artifact_id: item.artifact_id.clone(),
        semantic_element_id: item.semantic_element_id.clone(),
        artifact_kind: item.artifact_kind.clone(),
        title: item.title.clone(),
        content_ref: item.content_ref.clone(),
        content: item.content.clone(),
        searchable_text: item.searchable_text.clone(),
        content_size_bytes: item.content_size_bytes,
        dependencies: item.dependencies.clone(),
        metadata: item.metadata.clone().unwrap_or_else(|| json!({})),
    }
}

pub(crate) fn record_log(
    input: Value,
    context: &mut PluginContext<'_>,
) -> Result<Value, PluginError> {
    let mut request: IndexLogRequest = parse(input, "semantic index log")?;
    if let Some(failures) = &mut request.failures {
        failures.truncate(MAX_INDEX_LOG_FAILURES);
    }
    require_non_empty(&request.provider_instance_id, "provider_instance_id")?;
    require_non_empty(&request.index_log_id, "index_log_id")?;
    require_non_empty(&request.status, "status")?;
    let key = request.project_root.as_deref().map_or_else(
        || storage::global_key("l", &[&request.provider_instance_id, &request.index_log_id]),
        |root| {
            storage::project_key(
                root,
                "l",
                &[&request.provider_instance_id, &request.index_log_id],
            )
        },
    );
    let provider_key = storage::scoped_key(
        "v",
        &request.provider_instance_id,
        "l",
        &[&request.index_log_id],
    );
    let existing: Option<Value> = storage::get(context, INDEX_LOGS, &key)?;
    let now = Utc::now().to_rfc3339();
    let created_at = existing
        .as_ref()
        .and_then(|value| value["created_at"].as_str())
        .unwrap_or(&now)
        .to_owned();
    let record = json!({
        "provider_instance_id": request.provider_instance_id,
        "semantic_source_id": request.semantic_source_id,
        "plugin_id": request.plugin_id,
        "project_root": request.project_root,
        "index_log_id": request.index_log_id,
        "status": request.status,
        "metrics": request.metrics,
        "content_fingerprint": request.content_fingerprint,
        "error": request.error,
        "failures": request.failures,
        "started_at": request.started_at,
        "completed_at": request.completed_at,
        "created_at": created_at,
        "updated_at": now
    });
    storage::put(context, INDEX_LOGS, &key, &record)?;
    storage::put(context, INDEX_LOGS_BY_PROVIDER, &provider_key, &record)?;
    if let Some(root) = request.project_root.as_deref() {
        crate::graph::record_activity(context, root)?;
    }
    Ok(json!({"index_log": record}))
}

pub(crate) fn latest_log(
    input: Value,
    context: &mut PluginContext<'_>,
) -> Result<Value, PluginError> {
    let request: LatestIndexLogRequest = parse(input, "semantic index log query")?;
    let (table, prefix) = if let Some(provider) = request.provider_instance_id.as_deref() {
        (
            INDEX_LOGS_BY_PROVIDER,
            Some(storage::scoped_prefix("v", provider, "l")),
        )
    } else {
        (
            INDEX_LOGS,
            request
                .project_root
                .as_deref()
                .map(|root| storage::project_prefix(root, "l")),
        )
    };
    let latest = storage::list::<Value>(context, table, prefix.as_deref())?
        .into_iter()
        .filter(|record| {
            request
                .provider_instance_id
                .as_ref()
                .is_none_or(|id| record["provider_instance_id"].as_str() == Some(id))
        })
        .filter(|record| {
            request
                .project_root
                .as_ref()
                .is_none_or(|root| record["project_root"].as_str() == Some(root))
        })
        .max_by_key(|record| record["updated_at"].as_str().unwrap_or_default().to_owned());
    Ok(json!({"index_log": latest}))
}

fn validate_batch(batch: &IndexBatchRequest) -> Result<(), PluginError> {
    require_non_empty(&batch.provider_instance_id, "provider_instance_id")?;
    require_non_empty(&batch.project_root, "project_root")?;
    let snapshot_field_count = [
        batch.ingestion_job_id.is_some(),
        batch.ingestion_page_index.is_some(),
        batch.ingestion_page_count.is_some(),
    ]
    .into_iter()
    .filter(|present| *present)
    .count();
    if snapshot_field_count != 0 && snapshot_field_count != 3 {
        return Err(invalid_snapshot_page(batch));
    }
    if let (Some(index), Some(count)) = (batch.ingestion_page_index, batch.ingestion_page_count)
        && (count == 0 || index >= count)
    {
        return Err(PluginError::new(
            "invalid_semantic_snapshot_page",
            format!(
                "invalid semantic snapshot page `{index}` of `{count}`; expected positive count and index below count"
            ),
            false,
        ));
    }
    for source in &batch.semantic_sources {
        require_non_empty(&source.semantic_source_id, "semantic_source_id")?;
    }
    let mut element_ids = BTreeSet::new();
    for element in &batch.semantic_elements {
        require_non_empty(&element.semantic_element_id, "semantic_element_id")?;
        if !element_ids.insert(element.semantic_element_id.as_str()) {
            return Err(PluginError::new(
                "invalid_semantic_index_batch",
                format!(
                    "duplicate semantic element `{}`; expected one incoming record per semantic element id",
                    element.semantic_element_id,
                ),
                false,
            ));
        }
        require_non_empty(&element.semantic_source_id, "semantic_source_id")?;
        require_non_empty(&element.path, "path")?;
    }
    let upserted = batch
        .semantic_artifacts
        .iter()
        .map(|artifact| artifact.artifact_id.as_str())
        .collect::<BTreeSet<_>>();
    for artifact_id in &batch.removed_artifact_ids {
        require_non_empty(artifact_id, "removed_artifact_ids entry")?;
        if upserted.contains(artifact_id.as_str()) {
            return Err(PluginError::new(
                "invalid_semantic_index_batch",
                format!(
                    "semantic artifact `{artifact_id}` is both removed and upserted; expected one mutation per artifact"
                ),
                false,
            ));
        }
    }
    Ok(())
}

fn incoming_relationships_unchecked(
    batch: &IndexBatchRequest,
    elements: &BTreeMap<String, SemanticElement>,
) -> Vec<SemanticRelationship> {
    let mut relationships = batch
        .semantic_relationships
        .iter()
        .map(|item| relationship_from_input(batch, item))
        .collect::<Vec<_>>();
    let mut parents = relationships
        .iter()
        .filter(|edge| edge.relationship_kind == "contains")
        .map(|edge| {
            (
                edge.source_element_id.clone(),
                edge.target_element_id.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    for element in elements.values() {
        let Some(parent_id) = element.parent_element_id.as_deref() else {
            continue;
        };
        if parents.insert((parent_id.to_owned(), element.semantic_element_id.clone())) {
            relationships.push(parent_relationship(
                batch,
                parent_id,
                &element.semantic_element_id,
            ));
        }
    }
    relationships
}

fn incoming_elements(batch: &IndexBatchRequest) -> BTreeMap<String, SemanticElement> {
    let mut elements = batch
        .semantic_elements
        .iter()
        .map(|item| {
            let element = SemanticElement {
                project_root: batch.project_root.clone(),
                semantic_element_id: item.semantic_element_id.clone(),
                semantic_source_id: item.semantic_source_id.clone(),
                path: item.path.clone(),
                element_kind: item.semantic_element_type.clone(),
                name: item.semantic_element_name.clone(),
                parent_element_id: item.parent_element_id.clone(),
                revision_dependencies: item.revision_dependencies.clone(),
                content_fingerprint: item.content_fingerprint.clone(),
                start_line: item.start_line,
                end_line: item.end_line,
                lifecycle: "active".into(),
                metadata: json!({
                    "provider_instance_id": batch.provider_instance_id,
                    "producer_element_id": item.semantic_element_id,
                    "indexer_metadata": item.metadata.clone().unwrap_or_else(|| json!({}))
                }),
            };
            (element.semantic_element_id.clone(), element)
        })
        .collect::<BTreeMap<_, _>>();
    for relationship in &batch.semantic_relationships {
        let Some(external) = external_element(batch, relationship, &elements) else {
            continue;
        };
        elements
            .entry(external.semantic_element_id.clone())
            .or_insert(external);
    }
    apply_denormalized_parents(&mut elements, &batch.semantic_relationships);
    elements
}

fn external_element(
    batch: &IndexBatchRequest,
    relationship: &SemanticRelationshipInput,
    elements: &BTreeMap<String, SemanticElement>,
) -> Option<SemanticElement> {
    if relationship.target_element_id.is_some() {
        return None;
    }
    let source = elements.get(&relationship.source_element_id)?;
    let target = relationship
        .target_locator
        .as_deref()
        .or(relationship.target_label.as_deref())
        .unwrap_or("external");
    let id = format!("external:{}", stable_external_hash(target));
    Some(SemanticElement {
        project_root: batch.project_root.clone(),
        semantic_element_id: id,
        semantic_source_id: source.semantic_source_id.clone(),
        path: source.path.clone(),
        element_kind: "external".into(),
        name: relationship
            .target_label
            .clone()
            .or_else(|| relationship.target_locator.clone())
            .unwrap_or_else(|| "external".into()),
        parent_element_id: None,
        revision_dependencies: Vec::new(),
        content_fingerprint: Some(format!(
            "fp1:{hash}:external:{hash}",
            hash = stable_external_hash(target),
        )),
        start_line: None,
        end_line: None,
        lifecycle: "active".into(),
        metadata: json!({"external": true, "target_locator": relationship.target_locator}),
    })
}

fn apply_denormalized_parents(
    elements: &mut BTreeMap<String, SemanticElement>,
    relationships: &[SemanticRelationshipInput],
) {
    for relationship in relationships.iter().filter(|item| {
        item.relationship_kind == "contains" || item.relationship_label == "contains"
    }) {
        let Some(target) = relationship.target_element_id.as_ref() else {
            continue;
        };
        if let Some(element) = elements.get_mut(target) {
            element.parent_element_id = Some(relationship.source_element_id.clone());
        }
    }
}

fn relationship_from_input(
    batch: &IndexBatchRequest,
    item: &SemanticRelationshipInput,
) -> SemanticRelationship {
    let target_id = item.target_element_id.clone().unwrap_or_else(|| {
        let target = item
            .target_locator
            .as_deref()
            .or(item.target_label.as_deref())
            .unwrap_or("external");
        format!("external:{}", stable_external_hash(target))
    });
    SemanticRelationship {
        project_root: batch.project_root.clone(),
        source_element_id: item.source_element_id.clone(),
        target_element_id: target_id,
        relationship_kind: item.relationship_kind.clone(),
        label: item.relationship_label.clone(),
        lifecycle: "active".into(),
        metadata: json!({
            "target_label": item.target_label, "target_locator": item.target_locator
        }),
    }
}

fn parent_relationship(
    batch: &IndexBatchRequest,
    parent_id: &str,
    child_id: &str,
) -> SemanticRelationship {
    SemanticRelationship {
        project_root: batch.project_root.clone(),
        source_element_id: parent_id.to_owned(),
        target_element_id: child_id.to_owned(),
        relationship_kind: "contains".into(),
        label: "contains".into(),
        lifecycle: "active".into(),
        metadata: json!({"derived_from": "parent_element_id"}),
    }
}

fn stable_external_hash(value: &str) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in value.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}
