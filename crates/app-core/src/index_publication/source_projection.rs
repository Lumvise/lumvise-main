//! Restart comparison uses producer output before accepted-ID reference rewriting.
use super::*;
use lumvise_contracts::{IndexBatchRequest, SemanticElementUpsert, SemanticRelationshipUpsert};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Included};

// Observed ~1.3 ms/element leaves headroom for staging and commit within the fixed 60 s deadline.
pub(super) const INCREMENTAL_PUBLICATION_ELEMENT_CAP: usize = 15_000;

#[derive(Default, serde::Serialize)]
struct ProjectedPath<'a> {
    elements: Vec<&'a SemanticElementUpsert>,
    relationships: Vec<&'a SemanticRelationshipUpsert>,
}

pub(super) fn projected_inventory(batch: &IndexBatchRequest) -> Result<Vec<IndexPathDigest>> {
    let paths = projected_paths(batch)?;
    paths
        .into_iter()
        .map(|(path, records)| {
            let mut digest = file_digest(path, &records.elements)?;
            let bytes = serde_json::to_vec(&records).map_err(lumvise_db_core::DbError::from)?;
            digest.projection_sha256 = Some(format!("{:x}", Sha256::digest(bytes)));
            Ok(digest)
        })
        .collect()
}

pub(super) fn affected_callers(
    batch: &IndexBatchRequest,
    changed: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    let paths = batch
        .semantic_elements
        .iter()
        .map(|element| (element.semantic_element_id.as_str(), element.path.as_str()))
        .collect::<BTreeMap<_, _>>();
    batch
        .semantic_relationships
        .iter()
        .filter_map(|edge| {
            let target = paths.get(edge.target_element_id.as_deref()?)?;
            changed
                .contains(*target)
                .then(|| {
                    paths
                        .get(edge.source_element_id.as_str())
                        .map(|path| (*path).to_owned())
                })
                .flatten()
        })
        .collect()
}

pub(super) fn bounded_changed_paths(
    batch: &IndexBatchRequest,
    changed: &std::collections::BTreeSet<String>,
    callers: &std::collections::BTreeSet<String>,
    accepted: &[IndexPathDigest],
    sent: &std::collections::BTreeSet<String>,
) -> std::collections::BTreeSet<String> {
    let mut counts = BTreeMap::<&str, usize>::new();
    for element in &batch.semantic_elements {
        *counts.entry(&element.path).or_default() += 1;
    }
    let candidates: Vec<&String> = changed.iter().chain(callers.difference(changed)).collect();
    let scopes: std::collections::BTreeSet<&str> = candidates
        .iter()
        .map(|path| path.trim_end_matches('/'))
        .collect();
    let known: std::collections::BTreeSet<&str> =
        accepted.iter().map(|entry| entry.path.as_str()).collect();
    let mut groups = Vec::new();
    for path in &candidates {
        // A replace scope owns its whole subtree (SemanticPartition::contains_path), so a path
        // inside another candidate's scope travels with that scope's group.
        let scope = path.trim_end_matches('/');
        if scope
            .match_indices('/')
            .any(|(end, _)| scopes.contains(&scope[..end]))
        {
            continue;
        }
        // shortcut: a changed directory whose subtree alone exceeds the cap is published as one
        // oversized chunk and may still hit the deadline; upgrade with path-exact replace scopes.
        let (below, after) = (format!("{scope}/"), format!("{scope}0"));
        let group: Vec<&str> = counts
            .range::<str, _>((Included(scope), Included(scope)))
            .chain(counts.range::<str, _>((Included(below.as_str()), Excluded(after.as_str()))))
            .map(|(member, _)| *member)
            .collect();
        let count: usize = group.iter().map(|member| counts[member]).sum();
        groups.push((*path, group, count));
    }
    // What was sent before goes last, so a file that keeps changing holds nothing back. New files
    // go first, because removed files leave with the first publication, and a renamed one keeps
    // its history only if both ends are in it. Callers stay behind what they call.
    groups.sort_by_key(|(path, _, _)| (sent.contains(*path), known.contains(path.as_str())));
    let mut selected = std::collections::BTreeSet::new();
    let mut elements = 0;
    for (path, group, count) in groups {
        if !selected.is_empty() && elements + count > INCREMENTAL_PUBLICATION_ELEMENT_CAP {
            continue;
        }
        selected.insert(path.clone());
        selected.extend(group.into_iter().map(str::to_owned));
        elements += count;
    }
    selected
}

/// Leaves out connections to elements that only a later publication stores; `outdated_callers`
/// then sends their files again.
pub(super) fn postpone_connections(
    batch: &mut IndexBatchRequest,
    selected: &std::collections::BTreeSet<String>,
    accepted: &BTreeMap<String, String>,
) {
    let later: std::collections::BTreeSet<_> = batch
        .semantic_elements
        .iter()
        .filter(|element| !selected.contains(&element.path))
        .map(|element| &element.semantic_element_id)
        .filter(|id| !accepted.contains_key(*id))
        .collect();
    batch.semantic_relationships.retain(|edge| {
        let target = edge.target_element_id.as_ref();
        target.is_none_or(|target| !later.contains(target))
    });
}

pub(super) fn outdated_callers(
    batch: &IndexBatchRequest,
    accepted: &BTreeMap<String, String>,
    connections: &[lumvise_db_core::SemanticRevisionConnection],
) -> std::collections::BTreeSet<String> {
    let owners: BTreeMap<_, _> = batch
        .semantic_elements
        .iter()
        .map(|element| (&element.semantic_element_id, &element.path))
        .collect();
    let previous: std::collections::BTreeSet<_> = connections
        .iter()
        .map(|edge| {
            let edge = &edge.relationship;
            (
                &edge.source_element_id,
                &edge.target_element_id,
                &edge.relationship_kind,
                &edge.label,
            )
        })
        .collect();
    batch
        .semantic_relationships
        .iter()
        .filter_map(|edge| {
            let target = edge.target_element_id.as_ref()?;
            let source = accepted
                .get(&edge.source_element_id)
                .unwrap_or(&edge.source_element_id);
            let target = accepted.get(target).unwrap_or(target);
            (!previous.contains(&(
                source,
                target,
                &edge.relationship_kind,
                &edge.relationship_label,
            )))
            .then(|| {
                owners
                    .get(&edge.source_element_id)
                    .map(|path| (*path).clone())
            })
            .flatten()
        })
        .collect()
}

fn projected_paths(batch: &IndexBatchRequest) -> Result<BTreeMap<&str, ProjectedPath<'_>>> {
    let mut paths = BTreeMap::<&str, ProjectedPath<'_>>::new();
    let mut owners = BTreeMap::new();
    for element in &batch.semantic_elements {
        paths
            .entry(&element.path)
            .or_default()
            .elements
            .push(element);
        owners.insert(element.semantic_element_id.as_str(), element.path.as_str());
    }
    for edge in &batch.semantic_relationships {
        let path = owners.get(edge.source_element_id.as_str()).ok_or_else(|| {
            invalid_checkpoint(
                &edge.source_element_id,
                "a projected source for each index relationship",
            )
        })?;
        paths
            .get_mut(path)
            .ok_or_else(|| invalid_checkpoint(*path, "a projected source path"))?
            .relationships
            .push(edge);
    }
    Ok(paths)
}

fn file_digest(path: &str, elements: &[&SemanticElementUpsert]) -> Result<IndexPathDigest> {
    let roots = elements
        .iter()
        .filter(|element| {
            element.metadata.as_ref().is_some_and(|metadata| {
                metadata["kind"] == "directory" || metadata["source_digest_sha256"].is_string()
            })
        })
        .collect::<Vec<_>>();
    let [root] = roots.as_slice() else {
        return Err(invalid_checkpoint(
            path,
            "one projected file/directory root with a scanner digest",
        ));
    };
    let metadata = root
        .metadata
        .as_ref()
        .ok_or_else(|| invalid_checkpoint(path, "source metadata"))?;
    let digest = IndexPathDigest {
        path: path.into(),
        directory: metadata["kind"] == "directory",
        source_sha256: metadata["source_digest_sha256"].as_str().map(str::to_owned),
        projection_sha256: None,
    };
    digest.validate()?;
    Ok(digest)
}
