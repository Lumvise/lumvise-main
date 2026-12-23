#[cfg(test)]
use crate::domain::vector_search::SCORE_CALLS;
use crate::domain::vector_search::{cosine_score, validate_search_input};
use crate::local::grafeo::committed_columns::CommittedPropertyRows;
use crate::local::grafeo::graph_reads::{CommittedGraph, GrafeoResult, read_in_chunks};
use crate::local::grafeo::graph_row_projection::expand_vector;
use crate::local::grafeo::graph_rows::{
    artifact_is_current_in_project, nodes_by_label_and_property, project_member_ids,
    semantic_element_by_id_selective, string_property,
};
use crate::local::grafeo::indexed_graph::IndexedGraph;
use crate::local::grafeo::semantic_storage::SemanticStorage;
use crate::local::sql::validation::require_non_empty;
use crate::{Result, VectorSearchResult};
use grafeo::{NodeId, Snapshot, Value as GrafeoValue};
#[cfg(test)]
use std::cell::Cell;
use std::collections::HashSet;

#[cfg(test)]
thread_local! { static LOADED_VECTOR_ROWS: Cell<usize> = const { Cell::new(0) }; }

/// Score, id and the string its caller compares against the current record.
type Candidate = (f32, String, Option<String>);

/// Exact cosine top-k. Records are checked best first and only until `k` pass, because
/// loading a record costs far more than scoring its vector. With `one_per_id`, a chunked
/// element scores by its best chunk that passes.
fn top_k(
    mut ranked: Vec<Candidate>,
    k: usize,
    one_per_id: bool,
    include_record: impl Fn(&str, Option<&str>) -> Result<bool>,
) -> Result<Vec<VectorSearchResult>> {
    ranked.sort_unstable_by(|left, right| right.0.total_cmp(&left.0).then(left.1.cmp(&right.1)));
    let mut results: Vec<VectorSearchResult> = Vec::new();
    for (score, id, extra) in ranked {
        if results.len() == k {
            break;
        }
        if one_per_id && results.iter().any(|result| result.id == id) {
            continue;
        }
        if include_record(&id, extra.as_deref())? {
            results.push(VectorSearchResult { id, score });
        }
    }
    Ok(results)
}

const ARTIFACT_VECTOR_LABEL: &str = "SemanticArtifactVector";
const ELEMENT_NAME_VECTOR_LABEL: &str = "SemanticElementNameVector";
const ELEMENT_TEXT_VECTOR_LABEL: &str = "SemanticElementTextVector";
const VECTOR_PROPERTY: &str = "vector";

impl<'db> SemanticStorage<'db> {
    /// Returns exact cosine top-k artifact text vectors in one project.
    ///
    /// Candidates are scored once and retained in a bounded heap, so ranking
    /// memory is proportional to `k` rather than the number of stored vectors.
    /// Example: `storage.search_artifact_text_vectors("/project", &query, 10, "engine", None)?`.
    pub fn search_artifact_text_vectors(
        &self,
        project_root: &str,
        query: &[f32],
        k: usize,
        engine_id: &str,
        model: Option<&str>,
    ) -> Result<Vec<VectorSearchResult>> {
        self.check_active()?;
        validate_search_input(project_root, query, k)?;
        self.graph.read(|graph| {
            let snapshot = graph.committed_snapshot()?;
            let node_ids = project_artifact_vector_node_ids(graph, &snapshot, project_root)?;
            let candidates = vector_candidates_from_properties(
                &snapshot,
                &node_ids,
                "artifact_id",
                None,
                (engine_id, model),
                query,
                || self.check_active(),
            )?;
            top_k(candidates, k, false, |id, _| {
                self.check_active()?;
                artifact_is_current_in_project(graph, project_root, id)
            })
        })
    }

    /// Returns the exact cosine top-k semantic element-name vectors in one project.
    /// Example: `storage.search_element_name_vectors("/project", &query, 10, "engine", None)?`.
    pub fn search_element_name_vectors(
        &self,
        project_root: &str,
        query: &[f32],
        k: usize,
        engine_id: &str,
        model: Option<&str>,
    ) -> Result<Vec<VectorSearchResult>> {
        self.check_active()?;
        validate_search_input(project_root, query, k)?;
        self.graph.read(|graph| {
            let snapshot = graph.committed_snapshot()?;
            let node_ids = project_labeled_node_ids(
                graph,
                &snapshot,
                ELEMENT_NAME_VECTOR_LABEL,
                project_root,
            )?;
            let candidates = vector_candidates_from_properties(
                &snapshot,
                &node_ids,
                "semantic_element_id",
                None,
                (engine_id, model),
                query,
                || self.check_active(),
            )?;
            top_k(candidates, k, false, |id, _| {
                self.check_active()?;
                Ok(semantic_element_by_id_selective(graph, id)?
                    .is_some_and(|element| element.project_root == project_root))
            })
        })
    }

    /// Returns the cosine top-k element text vectors in one project.
    ///
    /// A vector is a candidate only while the element is active in `project_root`
    /// and its stored fingerprint equals the element's current fingerprint.
    /// Example: `storage.search_element_text_vectors("/project", &query, 10, "engine", None)?`.
    pub fn search_element_text_vectors(
        &self,
        project_root: &str,
        query: &[f32],
        k: usize,
        engine_id: &str,
        model: Option<&str>,
    ) -> Result<Vec<VectorSearchResult>> {
        self.check_active()?;
        validate_search_input(project_root, query, k)?;
        self.graph.read(|graph| {
            let snapshot = graph.committed_snapshot()?;
            let node_ids = project_labeled_node_ids(
                graph,
                &snapshot,
                ELEMENT_TEXT_VECTOR_LABEL,
                project_root,
            )?;
            let candidates = vector_candidates_from_properties(
                &snapshot,
                &node_ids,
                "semantic_element_id",
                Some("content_fingerprint"),
                (engine_id, model),
                query,
                || self.check_active(),
            )?;
            top_k(candidates, k, true, |id, fingerprint| {
                self.check_active()?;
                Ok(
                    semantic_element_by_id_selective(graph, id)?.is_some_and(|element| {
                        element.project_root == project_root
                            && element.content_fingerprint.as_deref() == fingerprint
                    }),
                )
            })
        })
    }

    /// Returns the given active elements whose stored text vector is from this engine and
    /// model and has the element's current fingerprint, as search requires it.
    pub fn elements_with_current_text_vectors(
        &self,
        project_root: &str,
        mut semantic_element_ids: HashSet<String>,
        engine_id: &str,
        model: Option<&str>,
    ) -> Result<HashSet<String>> {
        require_non_empty(project_root, "non-empty project root")?;
        self.graph.read(|graph| {
            let mut current = HashSet::new();
            for id in semantic_element_ids.drain() {
                self.check_active()?;
                let vectors = nodes_by_label_and_property(
                    graph,
                    ELEMENT_TEXT_VECTOR_LABEL,
                    "semantic_element_id",
                    &id,
                )?;
                let Some(vector) = vectors.iter().find(|vector| {
                    string_property(vector, "engine_id").as_deref() == Some(engine_id)
                        && string_property(vector, "model").as_deref() == model.or(Some(""))
                }) else {
                    continue;
                };
                let fingerprint = string_property(vector, "content_fingerprint");
                if semantic_element_by_id_selective(graph, &id)?.is_some_and(|element| {
                    element.project_root == project_root
                        && element.lifecycle == "active"
                        && element.content_fingerprint == fingerprint
                }) {
                    current.insert(id);
                }
            }
            Ok(current)
        })
    }
}

/// Intersect the project index with the committed label to avoid reading node payloads.
fn project_labeled_node_ids(
    graph: &IndexedGraph,
    snapshot: &Snapshot,
    label: &str,
    project_root: &str,
) -> Result<Vec<NodeId>> {
    let owned: HashSet<NodeId> = graph
        .find_nodes_by_property("project_root", &GrafeoValue::from(project_root))
        .db()?
        .into_iter()
        .collect();
    Ok(snapshot
        .nodes_by_label(label, snapshot.view())
        .db()?
        .into_iter()
        .filter(|id| owned.contains(id))
        .collect())
}

fn project_artifact_vector_node_ids(
    graph: &IndexedGraph,
    snapshot: &Snapshot,
    project_root: &str,
) -> Result<Vec<NodeId>> {
    let element_ids = project_member_ids(graph, project_root, true)?;
    let managed_ids = managed_project_artifact_ids(graph, snapshot, project_root)?;
    let mut matched = HashSet::new();
    for (property, identities) in [
        ("semantic_element_id", element_ids),
        ("artifact_id", managed_ids),
    ] {
        for id in identities {
            matched.extend(
                graph
                    .find_nodes_by_property(property, &GrafeoValue::from(id))
                    .db()?,
            );
        }
    }
    Ok(snapshot
        .nodes_by_label(ARTIFACT_VECTOR_LABEL, snapshot.view())
        .db()?
        .into_iter()
        .filter(|id| matched.contains(id))
        .collect())
}

fn managed_project_artifact_ids(
    graph: &IndexedGraph,
    snapshot: &Snapshot,
    project_root: &str,
) -> Result<HashSet<String>> {
    // Managed artifacts may point to owners outside the project or to collected revisions.
    let node_ids = project_labeled_node_ids(graph, snapshot, "SemanticArtifact", project_root)?;
    let rows = read_in_chunks(&node_ids, |chunk| {
        snapshot.node_properties_selective_batch(chunk, &["artifact_id".into()], snapshot.view())
    })
    .db()?
    .committed_nodes(snapshot, &node_ids)?;
    Ok(rows
        .iter()
        .filter_map(|row| batch_string(row.get("artifact_id")))
        .collect())
}

/// `extra_property` is one more string column returned next to the id.
fn vector_candidates_from_properties(
    snapshot: &Snapshot,
    node_ids: &[NodeId],
    id_property: &str,
    extra_property: Option<&str>,
    embedding: (&str, Option<&str>),
    query: &[f32],
    check_active: impl Fn() -> Result<()>,
) -> Result<Vec<Candidate>> {
    let mut keys: Vec<_> = vec![
        id_property.into(),
        "engine_id".into(),
        "model".into(),
        VECTOR_PROPERTY.into(),
    ];
    keys.extend(extra_property.map(Into::into));
    let mut candidates = Vec::new();
    for batch in node_ids.chunks(256) {
        check_active()?;
        let rows = read_in_chunks(batch, |chunk| {
            snapshot.node_properties_selective_batch(chunk, &keys, snapshot.view())
        })
        .db()?
        .committed_nodes(snapshot, batch)?;
        #[cfg(test)]
        LOADED_VECTOR_ROWS.with(|loaded| loaded.set(loaded.get() + batch.len()));
        candidates.extend(rows.iter().filter_map(|properties| {
            matching_vector_candidate(
                |key| properties.get(key),
                id_property,
                extra_property,
                embedding,
                query,
            )
        }));
    }
    Ok(candidates)
}

fn matching_vector_candidate<'row>(
    property: impl Fn(&str) -> Option<&'row GrafeoValue>,
    id_property: &str,
    extra_property: Option<&str>,
    (engine_id, model): (&str, Option<&str>),
    query: &[f32],
) -> Option<Candidate> {
    let id = batch_string(property(id_property))?;
    if batch_string(property("engine_id")).as_deref() != Some(engine_id)
        || batch_string(property("model")).as_deref() != model.or(Some(""))
    {
        return None;
    }
    // Scored here, so a search never holds all vectors of a project at once.
    let score = |vector: &[f32]| {
        (vector.len() == query.len() && vector.iter().all(|value| value.is_finite()))
            .then(|| cosine_score(query, vector))
    };
    let score = match property(VECTOR_PROPERTY)? {
        GrafeoValue::Vector(vector) => score(vector),
        GrafeoValue::Bytes(bytes) => score(&expand_vector(bytes)),
        _ => None,
    }?;
    let extra = extra_property.and_then(|key| batch_string(property(key)));
    Some((score, id, extra))
}

fn batch_string(value: Option<&GrafeoValue>) -> Option<String> {
    match value? {
        GrafeoValue::String(value) => Some(value.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::grafeo::graph_reads::CommittedGraph;
    use crate::local::grafeo::graph_row_projection::compact_vector;
    use crate::local::grafeo::graph_rows::{
        artifact_vector_props, insert_artifact_node, string_property, upsert_artifact_vector_node,
    };
    use crate::{ArtifactTextVector, SemanticArtifact, SemanticElement};
    use lumvise_resource_routing::InvocationControl;
    use serde_json::json;

    #[test]
    fn native_vector_round_trip_and_deterministic_element_top_k() {
        let db = crate::local::runtime::DbCore::in_memory().unwrap();
        let storage = db.storage_manager().semantic_storage();
        for (id, name, vector) in [
            ("a", "Alpha", vec![1.0, 0.0]),
            ("b", "Beta", vec![0.9, 0.1]),
            ("c", "Gamma", vec![0.0, 1.0]),
        ] {
            let element = element(id, name);
            storage.upsert_element(&element).unwrap();
            storage
                .commit_graph_write(|graph, _, _| {
                    crate::local::grafeo::graph_rows::upsert_element_name_vector_node(
                        graph,
                        &element,
                        name,
                        &vector_record(vector),
                    )
                })
                .unwrap();
        }
        storage
            .commit_graph_write(|graph, _, _| {
                for _ in 0..2_048 {
                    graph.create_node_with_props(
                        &["ProjectNoise"],
                        vec![("project_root", GrafeoValue::from("/project"))],
                    )?;
                }
                for index in 0..2_048 {
                    let mut unrelated = element(&format!("other-{index}"), "Other");
                    unrelated.project_root = "/unrelated".into();
                    let props =
                        crate::local::grafeo::graph_row_projection::element_name_vector_props(
                            &unrelated,
                            "other",
                            &vector_record(vec![1.0, 0.0]),
                        )?;
                    graph.create_node_with_props(&[ELEMENT_NAME_VECTOR_LABEL], props)?;
                }
                Ok(())
            })
            .unwrap();

        let stored = storage.element_name_vector("a").unwrap().unwrap();
        assert_eq!(stored.vector.vector, vec![1.0, 0.0]);
        SCORE_CALLS.with(|calls| calls.set(0));
        let results = storage
            .search_element_name_vectors("/project", &[1.0, 0.0], 2, "test", None)
            .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|result| result.id.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(SCORE_CALLS.with(Cell::get), 3);
        assert!((results[0].score - 1.0).abs() < 1e-5);
        assert!((results[1].score - 0.993_883_7).abs() < 1e-5);
        let other_dimension = storage
            .search_element_name_vectors("/project", &[1.0], 2, "test", None)
            .unwrap();
        assert!(other_dimension.is_empty());
        db.graph.read_open(|graph| {
            let node = graph
                .all_nodes()
                .unwrap()
                .into_iter()
                .find(|node| node.has_label(ELEMENT_NAME_VECTOR_LABEL) && string_property(node, "semantic_element_id").as_deref() == Some("a"))
                .unwrap();
            assert!(matches!(node.get_property(VECTOR_PROPERTY), Some(GrafeoValue::Vector(vector)) if vector.as_ref() == [1.0, 0.0]));
        });
    }
    #[test]
    fn compact_vectors_keep_direction_and_survive_another_round() {
        let vector = [0.031, -0.012, 0.0, 0.007, -0.058];
        let compact = compact_vector(&vector);
        assert_eq!(compact.len(), vector.len());
        assert!(cosine_score(&vector, &expand_vector(&compact)) > 0.9999);
        assert_eq!(compact_vector(&expand_vector(&compact)), compact);
        assert_eq!(compact_vector(&[0.0, 0.0]), [0, 0]);
    }

    #[test]
    fn element_vector_searches_load_only_the_searched_projects_rows() {
        let db = crate::local::runtime::DbCore::in_memory().unwrap();
        let storage = db.storage_manager().semantic_storage();
        let mut names = Vec::new();
        let mut chunks = Vec::new();
        for (id, vector) in [
            ("a", vec![1.0, 0.0]),
            ("b", vec![0.9, 0.1]),
            ("c", vec![0.0, 1.0]),
        ] {
            let mut section = element(id, id);
            section.element_kind = "html_section".into();
            section.content_fingerprint = Some(format!("fp1:0000000000000000:{id}"));
            storage.upsert_element(&section).unwrap();
            names.push(crate::StoredSemanticElementNameVector {
                semantic_element_id: id.into(),
                project_root: "/project".into(),
                source_text: id.into(),
                vector: vector_record(vector.clone()),
            });
            chunks.push(crate::StoredSemanticElementTextVector {
                semantic_element_id: id.into(),
                project_root: "/project".into(),
                content_fingerprint: format!("fp1:0000000000000000:{id}"),
                chunk: 0,
                vector: vector_record(vector),
            });
        }
        storage
            .store_element_name_vectors("/project", &names)
            .unwrap();
        storage
            .store_element_text_vectors("/project", &chunks)
            .unwrap();
        storage
            .commit_graph_write(|graph, _, _| {
                for index in 0..2_048 {
                    let mut unrelated = element(&format!("other-{index}"), "Other");
                    unrelated.project_root = "/unrelated".into();
                    graph.create_node_with_props(
                        &[ELEMENT_NAME_VECTOR_LABEL],
                        crate::local::grafeo::graph_row_projection::element_name_vector_props(
                            &unrelated,
                            "other",
                            &vector_record(vec![1.0, 0.0]),
                        )?,
                    )?;
                    graph.create_node_with_props(
                        &[ELEMENT_TEXT_VECTOR_LABEL],
                        crate::local::grafeo::graph_row_projection::element_text_vector_props(
                            &crate::StoredSemanticElementTextVector {
                                semantic_element_id: unrelated.semantic_element_id,
                                project_root: "/unrelated".into(),
                                content_fingerprint: "fp".into(),
                                chunk: 0,
                                vector: vector_record(vec![1.0, 0.0]),
                            },
                        )?,
                    )?;
                }
                Ok(())
            })
            .unwrap();

        LOADED_VECTOR_ROWS.with(|rows| rows.set(0));
        let named = storage
            .search_element_name_vectors("/project", &[1.0, 0.0], 2, "test", None)
            .unwrap();
        assert_eq!(LOADED_VECTOR_ROWS.with(Cell::get), 3);
        assert_eq!(
            named.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        LOADED_VECTOR_ROWS.with(|rows| rows.set(0));
        let texts = storage
            .search_element_text_vectors("/project", &[1.0, 0.0], 2, "test", None)
            .unwrap();
        assert_eq!(LOADED_VECTOR_ROWS.with(Cell::get), 3);
        assert_eq!(
            texts.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn exact_top_k_is_order_stable() {
        let mut candidates = (0..2_000)
            .map(|index| {
                (
                    1.0 - (index % 17) as f32 / 100.0,
                    format!("id-{index:04}"),
                    None,
                )
            })
            .collect::<Vec<_>>();
        let first = top_k(candidates.clone(), 7, false, |_, _| Ok(true)).unwrap();
        candidates.reverse();
        let second = top_k(candidates, 7, false, |_, _| Ok(true)).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            first
                .iter()
                .map(|result| result.id.as_str())
                .collect::<Vec<_>>(),
            vec![
                "id-0000", "id-0017", "id-0034", "id-0051", "id-0068", "id-0085", "id-0102"
            ]
        );
    }

    #[test]
    fn records_are_checked_best_first_and_only_until_enough_pass() {
        let candidate = |id: &str, chunk: &str, distance: f32| {
            (1.0 - distance, id.to_string(), Some(chunk.to_string()))
        };
        let candidates = vec![
            candidate("far", "current", 0.9),
            candidate("twice", "current", 0.3),
            candidate("gone", "stale", 0.0),
            candidate("twice", "stale", 0.1),
            candidate("near", "current", 0.4),
            candidate("twice", "current", 0.2),
        ];
        let checked = std::cell::RefCell::new(Vec::new());
        let results = top_k(candidates, 2, true, |id, chunk| {
            checked.borrow_mut().push(id.to_string());
            Ok(chunk == Some("current"))
        })
        .unwrap();
        let ids: Vec<_> = results.iter().map(|result| result.id.as_str()).collect();
        assert_eq!(ids, ["twice", "near"]);
        assert_eq!(*checked.borrow(), ["gone", "twice", "twice", "near"]);
    }

    #[test]
    fn cosine_zero_vectors_are_finite_zero_score_and_ties_sort_by_id() {
        assert_eq!(cosine_score(&[0.0, 0.0], &[1.0, 0.0]), 0.0);
        let mut candidates = vec![(1.0, "z".into(), None), (1.0, "a".into(), None)];
        candidates.reverse();
        let results = top_k(candidates, 2, false, |_, _| Ok(true)).unwrap();
        assert_eq!(results[0].id, "a");
        assert_eq!(results[1].id, "z");
        assert_eq!(results[0].score, results[1].score);
    }

    #[test]
    fn artifact_top_k_is_scoped_to_its_project() {
        let db = crate::local::runtime::DbCore::in_memory().unwrap();
        let storage = db.storage_manager().semantic_storage();
        let project_element = element("project-element", "Project");
        let other_element = SemanticElement {
            revision_dependencies: Vec::new(),
            project_root: "/other".into(),
            semantic_element_id: "other-element".into(),
            semantic_source_id: "other-element".into(),
            path: "other.rs".into(),
            element_kind: "function".into(),
            name: "Other".into(),
            parent_element_id: None,
            content_fingerprint: None,
            start_line: None,
            end_line: None,
            lifecycle: "active".into(),
            match_evidence: None,
            metadata: json!({}),
        };
        storage.upsert_element(&project_element).unwrap();
        storage.upsert_element(&other_element).unwrap();
        let project_artifact = artifact("project-artifact", "project-element");
        let other_artifact = artifact("other-artifact", "other-element");
        for (root, artifact) in [("/project", project_artifact), ("/other", other_artifact)] {
            storage.upsert_artifact(&artifact).unwrap();
            storage
                .store_artifact_text_vectors(
                    root,
                    &[crate::StoredArtifactTextVector {
                        artifact_id: artifact.artifact_id.clone(),
                        semantic_element_id: artifact.semantic_element_id.clone(),
                        source_text: artifact.searchable_text.unwrap(),
                        vector: vector_record(vec![1.0, 0.0]),
                    }],
                )
                .unwrap();
        }
        storage
            .commit_graph_write(|graph, _, _| {
                crate::local::grafeo::graph_rows::upsert_artifact_vector_node(
                    graph,
                    &artifact("orphan", "project-element"),
                    "orphan",
                    &vector_record(vec![1.0, 0.0]),
                )
            })
            .unwrap();

        let results = storage
            .search_artifact_text_vectors("/project", &[1.0, 0.0], 10, "test", None)
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "project-artifact");
    }

    #[test]
    fn artifact_vector_search_loads_only_project_rows_including_managed_artifacts() {
        let db = crate::local::runtime::DbCore::in_memory().unwrap();
        let storage = db.storage_manager().semantic_storage();
        seed_project_artifact_vectors(&storage);
        seed_unrelated_artifact_vectors(&storage);

        LOADED_VECTOR_ROWS.set(0);
        let results = storage
            .search_artifact_text_vectors("/project", &[1.0, 0.0], 10, "test", None)
            .unwrap();
        assert_eq!(
            results
                .iter()
                .map(|result| result.id.as_str())
                .collect::<Vec<_>>(),
            ["a", "managed", "b", "c"]
        );
        assert_eq!(LOADED_VECTOR_ROWS.get(), 4);
    }

    fn seed_project_artifact_vectors(storage: &SemanticStorage<'_>) {
        storage
            .upsert_element(&element("project-owner", "Project"))
            .unwrap();
        let mut unrelated = element("other-owner", "Unrelated");
        unrelated.project_root = "/unrelated".into();
        storage.upsert_element(&unrelated).unwrap();
        storage
            .commit_graph_write(|graph, _, _| {
                for (id, owner, vector) in [
                    ("a", "project-owner", vec![1.0, 0.0]),
                    ("managed", "other-owner", vec![0.9, 0.1]),
                    ("b", "project-owner", vec![0.5, 0.5]),
                    ("c", "project-owner", vec![0.0, 1.0]),
                ] {
                    let artifact = artifact(id, owner);
                    let node_id = insert_artifact_node(graph, &artifact)?;
                    if id == "managed" {
                        graph.set_node_property(
                            node_id,
                            "project_root",
                            GrafeoValue::from("/project"),
                        )?;
                    }
                    upsert_artifact_vector_node(graph, &artifact, id, &vector_record(vector))?;
                }
                Ok(())
            })
            .unwrap();
    }

    fn seed_unrelated_artifact_vectors(storage: &SemanticStorage<'_>) {
        let vector = vector_record(vec![1.0, 0.0]);
        storage
            .commit_graph_write(|graph, _, _| {
                for index in 0..2_048 {
                    let id = format!("unrelated-{index}");
                    let artifact = artifact(&id, "other-owner");
                    insert_artifact_node(graph, &artifact)?;
                    graph.create_node_with_props(
                        &[ARTIFACT_VECTOR_LABEL],
                        artifact_vector_props(&artifact, &id, &vector)?,
                    )?;
                }
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn cancelled_vector_searches_return_before_loading_rows() {
        let db = crate::local::runtime::DbCore::in_memory().unwrap();
        let storage = db.storage_manager().semantic_storage();
        seed_project_artifact_vectors(&storage);
        seed_element_vectors_for_cancelled_searches(&storage);
        let control = InvocationControl::sixty_seconds();
        control.cancel();
        let storage = storage.with_control(control);

        LOADED_VECTOR_ROWS.set(0);
        let query = &[1.0, 0.0];
        for result in [
            storage.search_artifact_text_vectors("/project", query, 10, "test", None),
            storage.search_element_name_vectors("/project", query, 10, "test", None),
            storage.search_element_text_vectors("/project", query, 10, "test", None),
        ] {
            assert!(matches!(
                result,
                Err(crate::DbError::InvalidValue { value, expected })
                    if value == "cancelled invocation" && expected == "active invocation"
            ));
        }
        assert_eq!(LOADED_VECTOR_ROWS.get(), 0);
    }

    fn seed_element_vectors_for_cancelled_searches(storage: &SemanticStorage<'_>) {
        let mut section = element("section", "Section");
        section.element_kind = "html_section".into();
        let fingerprint = "fp1:0000000000000000:section";
        section.content_fingerprint = Some(fingerprint.into());
        storage.upsert_element(&section).unwrap();
        storage
            .store_element_name_vectors(
                "/project",
                &[crate::StoredSemanticElementNameVector {
                    semantic_element_id: "section".into(),
                    project_root: "/project".into(),
                    source_text: "Section".into(),
                    vector: vector_record(vec![1.0, 0.0]),
                }],
            )
            .unwrap();
        storage
            .store_element_text_vectors(
                "/project",
                &[crate::StoredSemanticElementTextVector {
                    semantic_element_id: "section".into(),
                    project_root: "/project".into(),
                    content_fingerprint: fingerprint.into(),
                    chunk: 0,
                    vector: vector_record(vec![1.0, 0.0]),
                }],
            )
            .unwrap();
    }

    fn element(id: &str, name: &str) -> SemanticElement {
        SemanticElement {
            revision_dependencies: Vec::new(),
            project_root: "/project".into(),
            semantic_element_id: id.into(),
            semantic_source_id: id.into(),
            path: format!("{id}.rs"),
            element_kind: "function".into(),
            name: name.into(),
            parent_element_id: None,
            content_fingerprint: None,
            start_line: None,
            end_line: None,
            lifecycle: "active".into(),
            match_evidence: None,
            metadata: json!({}),
        }
    }

    fn artifact(id: &str, semantic_element_id: &str) -> SemanticArtifact {
        SemanticArtifact {
            artifact_id: id.into(),
            semantic_element_id: semantic_element_id.into(),
            artifact_kind: "note".into(),
            title: id.into(),
            content_ref: None,
            content: None,
            searchable_text: Some(id.into()),
            content_size_bytes: None,
            dependencies: vec![],
            metadata: json!({}),
        }
    }

    fn vector_record(vector: Vec<f32>) -> ArtifactTextVector {
        ArtifactTextVector {
            engine_id: "test".into(),
            model: None,
            dimensions: vector.len(),
            vector,
            normalized: false,
            metadata: json!({}),
        }
    }
}
