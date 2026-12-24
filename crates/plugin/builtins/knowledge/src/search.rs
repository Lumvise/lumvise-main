//! Knowledge search owns query embedding, artifact scoring and the final merge.
//! Document discovery and access checks remain in the document owner.

mod cache;
use cache::SearchCache;
use std::{cmp::Ordering, collections::BTreeMap, sync::Arc};

use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{KnowledgeArtifact, artifact, artifact::SearchRequest, outdated, storage};

pub(crate) const EMBED_BATCH_SIZE: usize = 64;
// Match neural.embed's input contract without dropping long artifact content.
const EMBED_TEXT_BYTES: usize = 32 * 1024;
const EMBED_REQUEST_BYTES: usize = 256 * 1024;
// Related fixture hits score 0.60–0.80; the reported unrelated requirements score 0.53.
pub(crate) const MIN_SEARCH_RELEVANCE_SCORE: f32 = 0.60;

/// MiniLM scores related texts far lower. On 300 Markdown sections, heading against body, 0.25
/// kept 70% of the right and 16% of the wrong pairs; Nomic at 0.60 kept 73% and 21%.
const MINILM_RELEVANCE_SCORE: f32 = 0.25;

/// The engine and model that made a vector; vectors of two identities are not comparable.
#[derive(Clone, Debug, Default, PartialEq)]
struct EmbeddingIdentity {
    engine_id: Option<String>,
    model: Option<String>,
}

impl EmbeddingIdentity {
    /// Identifies a stored vector by its text and by what embedded it.
    fn fingerprint(&self, text: &str) -> String {
        let [engine_id, model] =
            [&self.engine_id, &self.model].map(|part| part.as_deref().unwrap_or_default());
        format!(
            "{:x}",
            md5::compute(format!("{engine_id}\0{model}\0{text}"))
        )
    }
}

pub(crate) struct QueryEmbedding {
    vector: Vec<f32>,
    identity: EmbeddingIdentity,
    /// Lower scores are unrelated texts for the model that made `vector`.
    min_score: f32,
}

pub(crate) fn query_embedding(
    query: &str,
    context: &mut PluginContext<'_>,
) -> Option<QueryEmbedding> {
    let text = *embedding_chunks(query).first()?;
    let (mut vectors, identity) = embed_request(context, &[text], "query").ok()?;
    let minilm = identity
        .model
        .as_ref()
        .is_some_and(|model| model.to_lowercase().contains("minilm"));
    Some(QueryEmbedding {
        vector: vectors.pop()?,
        identity,
        min_score: if minilm {
            MINILM_RELEVANCE_SCORE
        } else {
            MIN_SEARCH_RELEVANCE_SCORE
        },
    })
}

#[derive(Clone, Deserialize, Serialize)]
struct KnowledgeTextVector {
    record_id: String,
    content_fingerprint: String,
    vector: Vec<f32>,
}

/// Owns derived vectors for this plugin process. Artifact reads still authorize every search.
#[derive(Default)]
pub(crate) struct KnowledgeSearchVectors {
    records: SearchCache<KnowledgeTextVector, { 48 * 1024 * 1024 }>,
    pub(crate) documents: SearchCache<crate::documents::DocumentText, { 16 * 1024 * 1024 }>,
}

impl KnowledgeSearchVectors {
    pub(crate) fn rank_texts(
        &self,
        query: &QueryEmbedding,
        texts: &[(&str, &str)],
        context: &mut PluginContext<'_>,
    ) -> Option<BTreeMap<String, f32>> {
        let mut scores = BTreeMap::new();
        let missing = texts
            .iter()
            .filter(|(id, text)| !self.append_cached_score(id, text, query, context, &mut scores))
            .collect::<Vec<_>>();
        for batch in missing.chunks(EMBED_BATCH_SIZE) {
            self.rank_missing(batch, query, context, &mut scores)?;
        }
        Some(scores)
    }

    fn append_cached_score(
        &self,
        id: &str,
        text: &str,
        query: &QueryEmbedding,
        context: &mut PluginContext<'_>,
        scores: &mut BTreeMap<String, f32>,
    ) -> bool {
        let Some(record) = self
            .find(id, context)
            .filter(|record| record.content_fingerprint == query.identity.fingerprint(text))
        else {
            return false;
        };
        let Some(score) = cosine(&query.vector, &record.vector) else {
            return false;
        };
        scores.insert(id.to_owned(), score);
        true
    }

    fn rank_missing(
        &self,
        texts: &[&(&str, &str)],
        query: &QueryEmbedding,
        context: &mut PluginContext<'_>,
        scores: &mut BTreeMap<String, f32>,
    ) -> Option<()> {
        let inputs = texts.iter().map(|(_, text)| *text).collect::<Vec<_>>();
        let (embeddings, identity) = required_embeddings(context, &inputs, "document").ok()?;
        // The model changed after the query was embedded; `None` makes the caller rank lexically.
        if identity != query.identity {
            return None;
        }
        let mut rows = Vec::new();
        for ((id, text), vector) in texts.iter().zip(embeddings) {
            let id = (*id).to_owned();
            scores.insert(id.clone(), cosine(&query.vector, &vector)?);
            rows.push((
                id.clone(),
                KnowledgeTextVector {
                    record_id: id.clone(),
                    content_fingerprint: identity.fingerprint(text),
                    vector,
                },
            ));
        }
        let _ = self.store_rows(context, rows);
        Some(())
    }

    fn store_rows(
        &self,
        context: &mut PluginContext<'_>,
        rows: Vec<(String, KnowledgeTextVector)>,
    ) -> Result<(), PluginError> {
        storage::put_rows(context, storage::VECTORS, &rows)?;
        for (id, record) in rows {
            self.remember(&id, record);
        }
        Ok(())
    }

    fn find(&self, id: &str, context: &mut PluginContext<'_>) -> Option<Arc<KnowledgeTextVector>> {
        if let Some(cached) = self.records.get(id) {
            return Some(cached);
        }
        let stored = storage::get(context, storage::VECTORS, id).ok()??;
        Some(self.remember(id, stored))
    }

    fn remember(&self, id: &str, record: KnowledgeTextVector) -> Arc<KnowledgeTextVector> {
        let bytes = record.record_id.capacity()
            + record.content_fingerprint.capacity()
            + record.vector.capacity() * size_of::<f32>();
        let record = Arc::new(record);
        self.records.insert(id, record.clone(), bytes);
        record
    }
}

pub(crate) fn search(
    request: &SearchRequest,
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Result<Value, PluginError> {
    crate::artifact::require(&request.query, "query")?;
    let artifacts = artifacts_for_search(request, context)?
        .into_iter()
        .filter(|item| artifact::filter_matches(item, request))
        .collect::<Vec<_>>();
    let embedding = query_embedding(&request.query, context);
    let (mode, mut results) = embedding
        .as_ref()
        .and_then(|query| vector_results(request, &artifacts, query, context, vectors))
        .unwrap_or_else(|| ("lexical", lexical_results(request, &artifacts)));
    let document_mode = crate::documents::append_search_hits(
        request,
        embedding.as_ref(),
        context,
        vectors,
        &mut results,
    )?;
    let min_score = embedding
        .as_ref()
        .map_or(MIN_SEARCH_RELEVANCE_SCORE, |query| query.min_score);
    results.retain(|hit| hit["score"].as_f64().unwrap_or_default() >= f64::from(min_score));
    let query = request.query.trim().to_lowercase();
    results.sort_by(|left, right| result_order(left, right, &query));
    results.truncate(request.limit.unwrap_or(20));
    mark_results(context, &artifacts, &mut results);
    let mode = document_mode
        .filter(|document_mode| *document_mode != mode)
        .map_or(mode, |_| "mixed");
    Ok(json!({"mode": mode, "results": results}))
}

/// Marks only the returned hits, so anchor lookups scale with the result limit, not the candidates.
fn mark_results(
    context: &mut PluginContext<'_>,
    artifacts: &[KnowledgeArtifact],
    results: &mut [Value],
) {
    let mut hits = artifacts
        .iter()
        .filter(|item| {
            results
                .iter()
                .any(|result| result["artifact_id"] == item.artifact_id.as_str())
        })
        .cloned()
        .collect::<Vec<_>>();
    outdated::mark(context, &mut hits);
    for hit in hits {
        let Some(signal) = hit.outdated else { continue };
        for result in results
            .iter_mut()
            .filter(|result| result["artifact_id"] == hit.artifact_id.as_str())
        {
            result["outdated"] = json!(signal);
        }
    }
}

fn artifacts_for_search(
    request: &SearchRequest,
    context: &mut PluginContext<'_>,
) -> Result<Vec<KnowledgeArtifact>, PluginError> {
    if let Some(element_id) = request.semantic_element_id.as_deref() {
        return storage::artifacts_for_elements(
            context,
            &std::collections::HashSet::from([element_id.to_owned()]),
            request.project_root.as_deref(),
        );
    }
    if let Some(project_root) = request.project_root.as_deref() {
        return storage::list_project_knowledge(context, project_root);
    }
    storage::list_all_knowledge(context)
}

fn vector_results(
    request: &SearchRequest,
    artifacts: &[KnowledgeArtifact],
    query: &QueryEmbedding,
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Option<(&'static str, Vec<Value>)> {
    let mut results = Vec::new();
    for batch in artifacts.chunks(EMBED_BATCH_SIZE) {
        let texts = batch.iter().map(searchable_text).collect::<Vec<_>>();
        let inputs = batch
            .iter()
            .zip(&texts)
            .map(|(artifact, text)| (artifact.artifact_id.as_str(), text.as_str()))
            .collect::<Vec<_>>();
        let scores = vectors.rank_texts(query, &inputs, context)?;
        // Literal title/tag/content matches must remain discoverable even when
        // an embedding model ranks unrelated records above them.
        for artifact in batch {
            let lexical = lexical_score(artifact, &request.query).unwrap_or_default();
            let score = scores.get(&artifact.artifact_id)?.max(lexical);
            if score >= query.min_score {
                results.push(result(artifact, score));
            }
        }
    }
    Some(("vector", results))
}

pub(crate) fn rebuild(
    project_root: Option<&str>,
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Result<Value, PluginError> {
    let artifacts = rebuild_artifacts(project_root, context)?;
    Ok(json!({"job": rebuild_batches(&artifacts, context, vectors)?}))
}

fn rebuild_artifacts(
    project_root: Option<&str>,
    context: &mut PluginContext<'_>,
) -> Result<Vec<KnowledgeArtifact>, PluginError> {
    match project_root {
        Some(root) => storage::list_project_knowledge(context, root),
        None => storage::list_all_knowledge(context),
    }
}

fn rebuild_batches(
    artifacts: &[KnowledgeArtifact],
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Result<Value, PluginError> {
    let mut rebuilt = 0;
    for batch in artifacts.chunks(EMBED_BATCH_SIZE) {
        match persist_batch(batch, context, vectors) {
            Ok(()) => rebuilt += batch.len(),
            Err(error) if error.code == "host_capability_unavailable" => {
                return Ok(unavailable_rebuild(rebuilt, error));
            }
            Err(error) => return Err(error),
        }
    }
    Ok(json!({"status": "completed", "vectors_rebuilt": rebuilt}))
}

fn unavailable_rebuild(vectors_rebuilt: usize, error: PluginError) -> Value {
    json!({
        "status": "unavailable",
        "vectors_rebuilt": vectors_rebuilt,
        "reason": error.message
    })
}

fn persist_batch(
    artifacts: &[KnowledgeArtifact],
    context: &mut PluginContext<'_>,
    cache: &KnowledgeSearchVectors,
) -> Result<(), PluginError> {
    let texts = artifacts.iter().map(searchable_text).collect::<Vec<_>>();
    let (vectors, identity) = required_embeddings(
        context,
        &texts.iter().map(String::as_str).collect::<Vec<_>>(),
        "document",
    )?;
    let rows = artifacts
        .iter()
        .zip(&texts)
        .zip(vectors)
        .map(|((artifact, text), vector)| {
            let record = KnowledgeTextVector {
                record_id: artifact.artifact_id.clone(),
                content_fingerprint: identity.fingerprint(text),
                vector,
            };
            (artifact.artifact_id.clone(), record)
        })
        .collect::<Vec<_>>();
    // Match embedding batches to existing atomic storage batches, avoiding
    // two process round trips for each individual cached vector.
    cache.store_rows(context, rows)
}

fn lexical_results(request: &SearchRequest, artifacts: &[KnowledgeArtifact]) -> Vec<Value> {
    artifacts
        .iter()
        .filter_map(|item| lexical_score(item, &request.query).map(|score| result(item, score)))
        .collect()
}

fn required_embeddings(
    context: &mut PluginContext<'_>,
    texts: &[&str],
    task: &str,
) -> Result<(Vec<Vec<f32>>, EmbeddingIdentity), PluginError> {
    let chunks = texts
        .iter()
        .map(|text| embedding_chunks(text))
        .collect::<Vec<_>>();
    let inputs = chunks.iter().flatten().copied().collect::<Vec<_>>();
    let (vectors, identity) = embed_bounded_chunks(context, &inputs, task)?;
    let dimensions = vectors.first().map_or(0, Vec::len);
    if vectors.iter().any(|vector| vector.len() != dimensions) {
        return Err(invalid_embeddings(
            &json!({"vectors": vectors}),
            inputs.len(),
        ));
    }
    Ok((merge_chunk_embeddings(&chunks, &vectors), identity))
}

fn embedding_chunks(mut text: &str) -> Vec<&str> {
    let mut chunks = Vec::new();
    while text.len() > EMBED_TEXT_BYTES {
        let mut end = EMBED_TEXT_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        chunks.push(&text[..end]);
        text = &text[end..];
    }
    chunks.push(text);
    chunks
}

fn embed_bounded_chunks(
    context: &mut PluginContext<'_>,
    mut chunks: &[&str],
    task: &str,
) -> Result<(Vec<Vec<f32>>, EmbeddingIdentity), PluginError> {
    let mut vectors = Vec::with_capacity(chunks.len());
    let mut identity = EmbeddingIdentity::default();
    while !chunks.is_empty() {
        let count = embedding_batch_count(chunks);
        let (batch, used) = embed_request(context, &chunks[..count], task)?;
        if !vectors.is_empty() && used != identity {
            return Err(PluginError::new(
                "embedding_model_changed",
                format!(
                    "texts were embedded by {identity:?} and {used:?}; expected one engine and model. Retry the request"
                ),
                true,
            ));
        }
        vectors.extend(batch);
        identity = used;
        chunks = &chunks[count..];
    }
    Ok((vectors, identity))
}

fn embedding_batch_count(chunks: &[&str]) -> usize {
    let mut bytes = 0;
    chunks
        .iter()
        .take(EMBED_BATCH_SIZE)
        .take_while(|text| {
            bytes += text.len();
            bytes <= EMBED_REQUEST_BYTES
        })
        .count()
}

fn merge_chunk_embeddings(chunks: &[Vec<&str>], vectors: &[Vec<f32>]) -> Vec<Vec<f32>> {
    let mut offset = 0;
    chunks
        .iter()
        .map(|parts| {
            let end = offset + parts.len();
            let merged = average_chunk_embedding(parts, &vectors[offset..end]);
            offset = end;
            merged
        })
        .collect()
}

fn average_chunk_embedding(chunks: &[&str], vectors: &[Vec<f32>]) -> Vec<f32> {
    if vectors.len() == 1 {
        return vectors[0].clone();
    }
    let total_bytes = chunks.iter().map(|text| text.len()).sum::<usize>() as f64;
    let mut average = vec![0.0_f64; vectors[0].len()];
    for (text, vector) in chunks.iter().zip(vectors) {
        let weight = text.len() as f64 / total_bytes;
        for (sum, value) in average.iter_mut().zip(vector) {
            *sum += f64::from(*value) * weight;
        }
    }
    average.into_iter().map(|value| value as f32).collect()
}

/// Returns the vectors and the engine and model that made them.
fn embed_request(
    context: &mut PluginContext<'_>,
    texts: &[&str],
    task: &str,
) -> Result<(Vec<Vec<f32>>, EmbeddingIdentity), PluginError> {
    let output = context.host_call("neural.embed", json!({"texts": texts, "task": task}))?;
    let vectors = output["vectors"]
        .as_array()
        .ok_or_else(|| invalid_embeddings(&output, texts.len()))?
        .iter()
        .map(decode_vector)
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| invalid_embeddings(&output, texts.len()))?;
    let dimensions = vectors.first().map_or(0, Vec::len);
    if vectors.len() == texts.len()
        && dimensions > 0
        && vectors.iter().all(|vector| vector.len() == dimensions)
    {
        let identity = EmbeddingIdentity {
            engine_id: output["engine_id"].as_str().map(Into::into),
            model: output["model"].as_str().map(Into::into),
        };
        return Ok((vectors, identity));
    }
    Err(invalid_embeddings(&output, texts.len()))
}

fn invalid_embeddings(output: &Value, expected_count: usize) -> PluginError {
    PluginError::new(
        "invalid_embedding_response",
        format!(
            "invalid neural.embed response `{output}`; expected {expected_count} equal-dimension vectors"
        ),
        false,
    )
}

fn decode_vector(value: &Value) -> Option<Vec<f32>> {
    value
        .as_array()?
        .iter()
        .map(|number| {
            let value = number.as_f64()? as f32;
            value.is_finite().then_some(value)
        })
        .collect()
}

fn cosine(left: &[f32], right: &[f32]) -> Option<f32> {
    if left.len() != right.len() || left.is_empty() {
        return None;
    }
    let dot = left.iter().zip(right).map(|(a, b)| a * b).sum::<f32>();
    let left_norm = left.iter().map(|value| value * value).sum::<f32>().sqrt();
    let right_norm = right.iter().map(|value| value * value).sum::<f32>().sqrt();
    Some(if left_norm <= f32::EPSILON || right_norm <= f32::EPSILON {
        0.0
    } else {
        dot / (left_norm * right_norm)
    })
}

fn lexical_score(artifact: &KnowledgeArtifact, query: &str) -> Option<f32> {
    let query = query.trim().to_lowercase();
    let title = artifact.title.to_lowercase();
    if title.trim() == query || artifact.artifact_id.to_lowercase() == query {
        return Some(1.0);
    }
    if title.contains(&query) {
        return Some(0.8);
    }
    if artifact.content.to_lowercase().contains(&query)
        || artifact
            .tags
            .iter()
            .any(|tag| tag.to_lowercase().contains(&query))
    {
        return Some(MIN_SEARCH_RELEVANCE_SCORE);
    }
    None
}

fn searchable_text(artifact: &KnowledgeArtifact) -> String {
    format!(
        "{}\n{}\n{}",
        artifact.title,
        artifact.tags.join(" "),
        artifact.content
    )
}

fn result(artifact: &KnowledgeArtifact, score: f32) -> Value {
    json!({
        "kind": "artifact",
        "artifact_id": artifact.artifact_id,
        "semantic_element_id": artifact.semantic_element_id,
        "knowledge_type": artifact.knowledge_type,
        "title": artifact.title,
        "status": artifact.lifecycle.status,
        "score": score
    })
}

fn result_order(left: &Value, right: &Value, query: &str) -> Ordering {
    let left_score = left["score"].as_f64().unwrap_or_default();
    let right_score = right["score"].as_f64().unwrap_or_default();
    let exact = |hit: &Value| {
        ["title", "document_id", "artifact_id"].iter().any(|key| {
            hit[*key].as_str().is_some_and(|text| {
                text.trim()
                    .chars()
                    .flat_map(char::to_lowercase)
                    .eq(query.chars())
            })
        })
    };
    exact(right)
        .cmp(&exact(left))
        .then_with(|| right_score.total_cmp(&left_score))
        .then_with(|| {
            left["artifact_id"]
                .as_str()
                .or(left["document_id"].as_str())
                .cmp(
                    &right["artifact_id"]
                        .as_str()
                        .or(right["document_id"].as_str()),
                )
        })
}
