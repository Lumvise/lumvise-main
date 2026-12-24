//! Document retrieval authorizes every search from current graph metadata. Only the text derived
//! from an immutable body is cached, so a warm search reads no bodies unless it returns them.

use std::{cmp::Ordering, collections::HashMap, sync::Arc};

use chrono::Utc;
use lumvise_contracts::{
    KnowledgeArtifactLifecycleV2, KnowledgeDocument, KnowledgeDocumentKind,
    ListKnowledgeDocumentsRequest,
};
use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde_json::{Value, json};

use super::{record_format as format, records};
use crate::{
    artifact::SearchRequest,
    search::{
        EMBED_BATCH_SIZE, KnowledgeSearchVectors, MIN_SEARCH_RELEVANCE_SCORE, QueryEmbedding,
    },
};

const DOCUMENT_SEARCH_RESULTS: usize = 10;
const COMBINED_SEARCH_RESULTS: usize = 20;
const EXACT_SCORE: f32 = 1.0;
const TITLE_CONTAINS_SCORE: f32 = 0.8;

/// Text derived from one immutable document body, valid for exactly one project, element and locator.
/// Example: a warm search ranks `searchable_text` without reading the body again.
pub(crate) struct DocumentText {
    owner: String,
    title: String,
    kind: KnowledgeDocumentKind,
    lifecycle: KnowledgeArtifactLifecycleV2,
    searchable_text: String,
}

impl DocumentText {
    fn new(document: &KnowledgeDocument, owner: &str) -> Self {
        Self {
            owner: owner.into(),
            title: document.title.clone(),
            kind: document.document_kind,
            lifecycle: document.lifecycle.clone(),
            searchable_text: format!(
                "{}\n{}\n{}\n{}",
                document.title,
                document.path.as_deref().unwrap_or_default(),
                document.tags.join(" "),
                document.content
            ),
        }
    }

    fn heap_bytes(&self) -> usize {
        let lifecycle = &self.lifecycle;
        [
            &lifecycle.status_changed_at,
            &lifecycle.expires_at,
            &lifecycle.superseded_by,
            &lifecycle.created_at,
            &lifecycle.updated_at,
        ]
        .iter()
        .map(|field| field.as_ref().map_or(0, String::capacity))
        .sum::<usize>()
            + self.owner.capacity()
            + self.title.capacity()
            + self.searchable_text.capacity()
    }
}

struct Query<'a> {
    /// Trimmed and lowercased.
    text: String,
    embedding: Option<&'a QueryEmbedding>,
    project_root: Option<&'a str>,
    kind: Option<KnowledgeDocumentKind>,
    include_inactive: bool,
    keep: usize,
}

impl Query<'_> {
    fn admits(&self, text: &DocumentText) -> bool {
        self.kind.is_none_or(|kind| kind == text.kind)
            && (self.include_inactive || crate::lifecycle::is_active(&text.lifecycle, Utc::now()))
    }

    /// An exact title or ID is always a hit; otherwise the phrase in the title, then every word anywhere.
    fn lexical_score(&self, text: &DocumentText, document_id: &str) -> Option<f32> {
        if [text.title.as_str(), document_id].iter().any(|exact| {
            exact
                .trim()
                .chars()
                .flat_map(char::to_lowercase)
                .eq(self.text.chars())
        }) {
            return Some(EXACT_SCORE);
        }
        if text.title.to_lowercase().contains(&self.text) {
            return Some(TITLE_CONTAINS_SCORE);
        }
        let haystack = text.searchable_text.to_lowercase();
        self.text
            .split_whitespace()
            .all(|word| haystack.contains(word))
            .then_some(MIN_SEARCH_RELEVANCE_SCORE)
    }
}

/// A retained winner: the current authorized element, plus the decoded document when it was just read.
struct Hit {
    element: Value,
    document_id: String,
    text: Arc<DocumentText>,
    score: f32,
    exact: bool,
    document: Option<KnowledgeDocument>,
}

impl Hit {
    fn project_root(&self) -> &str {
        self.element["project_root"].as_str().unwrap_or_default()
    }

    fn order(&self, other: &Self) -> Ordering {
        other
            .exact
            .cmp(&self.exact)
            .then_with(|| other.score.total_cmp(&self.score))
            .then_with(|| self.document_id.cmp(&other.document_id))
            .then_with(|| self.project_root().cmp(other.project_root()))
    }
}

struct Scan {
    mode: &'static str,
    hits: Vec<Hit>,
    /// Active document roots of every scanned project, from the same snapshot as the hits.
    roots: Vec<Value>,
}

pub(super) fn search(
    input: Value,
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Result<Value, PluginError> {
    let text = crate::required_input(&input, "query")?;
    let request: ListKnowledgeDocumentsRequest = crate::parse(input, "document search filters")?;
    let embedding = crate::search::query_embedding(&text, context);
    let query = Query {
        text: text.trim().to_lowercase(),
        embedding: embedding.as_ref(),
        project_root: request.project_root.as_deref(),
        kind: request.document_kind,
        include_inactive: request.include_inactive,
        keep: DOCUMENT_SEARCH_RESULTS,
    };
    let mut scan = scan_documents(&query, context, vectors)?;
    hydrate_warm_hits(&mut scan, context)?;
    let documents = scan
        .hits
        .iter()
        .filter_map(|hit| {
            let mut value = json!(hit.document.as_ref()?);
            value["score"] = json!(hit.score);
            Some(value)
        })
        .collect::<Vec<_>>();
    Ok(json!({"mode": scan.mode, "total": documents.len(), "documents": documents}))
}

/// Add metadata-only document hits to the combined Knowledge search; bodies are never read for these.
/// Example: `search_knowledge` passes its one query embedding and merges by score.
pub(crate) fn append_search_hits(
    request: &SearchRequest,
    embedding: Option<&QueryEmbedding>,
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
    results: &mut Vec<Value>,
) -> Result<Option<&'static str>, PluginError> {
    if request.semantic_element_id.is_some() || request.knowledge_type.is_some() {
        return Ok(None);
    }
    let query = Query {
        text: request.query.trim().to_lowercase(),
        embedding,
        project_root: request.project_root.as_deref(),
        kind: None,
        include_inactive: request.include_inactive == Some(true),
        keep: request.limit.unwrap_or(COMBINED_SEARCH_RESULTS),
    };
    let scan = scan_documents(&query, context, vectors)?;
    results.extend(scan.hits.iter().map(|hit| {
        json!({
            "kind": "document", "project_root": hit.project_root(), "document_id": hit.document_id,
            "semantic_element_id": hit.element["semantic_element_id"],
            "document_kind": hit.text.kind, "title": hit.text.title,
            "status": hit.text.lifecycle.status, "score": hit.score
        })
    }));
    Ok((!scan.hits.is_empty()).then_some(scan.mode))
}

/// Ranks with vectors when every batch can be embedded; otherwise the whole search is lexical.
fn scan_documents(
    query: &Query<'_>,
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Result<Scan, PluginError> {
    if let Some(embedding) = query.embedding
        && let Some(scan) = scan(query, Some(embedding), context, vectors)?
    {
        return Ok(scan);
    }
    Ok(scan(query, None, context, vectors)?.expect("a lexical scan ranks without embeddings"))
}

/// `None` when a vector batch could not be embedded.
fn scan(
    query: &Query<'_>,
    embedding: Option<&QueryEmbedding>,
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Result<Option<Scan>, PluginError> {
    let mut scan = Scan {
        mode: if embedding.is_some() {
            "vector"
        } else {
            "lexical"
        },
        hits: Vec::new(),
        roots: Vec::new(),
    };
    for root in records::project_roots(context, query.project_root)? {
        let elements = records::visible_elements(context, &root, false)?;
        scan.roots.extend(
            elements
                .iter()
                .filter(|element| format::is_root(element) && element["lifecycle"] == "active")
                .cloned(),
        );
        let mut documents = Vec::new();
        for element in &elements {
            if element["lifecycle"] != "inactive"
                && let Some(locator) = format::locator(element)?
            {
                documents.push((element, locator));
            }
        }
        for chunk in documents.chunks(EMBED_BATCH_SIZE) {
            let loaded = load_texts(&root, chunk, &scan.roots, context, vectors)?;
            let loaded = loaded
                .into_iter()
                .filter(|loaded| query.admits(&loaded.text))
                .collect::<Vec<_>>();
            let inputs = loaded
                .iter()
                .map(|loaded| (loaded.element_id(), loaded.text.searchable_text.as_str()))
                .collect::<Vec<_>>();
            let scores = match embedding {
                Some(embedding) => match vectors.rank_texts(embedding, &inputs, context) {
                    Some(scores) => scores,
                    None => return Ok(None),
                },
                None => Default::default(),
            };
            for loaded in loaded {
                let vector = scores.get(loaded.element_id()).copied().unwrap_or_default();
                let lexical = query.lexical_score(&loaded.text, loaded.document_id);
                if lexical.is_none() && vector <= 0.0 {
                    continue;
                }
                scan.hits.push(Hit {
                    element: loaded.element.clone(),
                    document_id: loaded.document_id.into(),
                    text: loaded.text,
                    score: lexical.unwrap_or_default().max(vector),
                    exact: lexical == Some(EXACT_SCORE),
                    document: loaded.document,
                });
            }
            scan.hits.sort_by(Hit::order);
            scan.hits.truncate(query.keep);
        }
    }
    Ok(Some(scan))
}

struct Loaded<'a> {
    element: &'a Value,
    document_id: &'a str,
    text: Arc<DocumentText>,
    /// Present only when this search had to read the body.
    document: Option<KnowledgeDocument>,
}

impl Loaded<'_> {
    fn element_id(&self) -> &str {
        self.element["semantic_element_id"]
            .as_str()
            .unwrap_or_default()
    }
}

/// Cached text is reused only under the same project, element and locator; misses are read in one batch.
fn load_texts<'a>(
    root: &str,
    chunk: &[(&'a Value, &'a Value)],
    roots: &[Value],
    context: &mut PluginContext<'_>,
    vectors: &KnowledgeSearchVectors,
) -> Result<Vec<Loaded<'a>>, PluginError> {
    let keys = chunk
        .iter()
        .map(|(element, locator)| format!("{root}\0{}\0{locator}", element["semantic_element_id"]))
        .collect::<Vec<_>>();
    let mut loaded = Vec::with_capacity(chunk.len());
    let mut missing = Vec::new();
    for (index, ((element, locator), key)) in chunk.iter().zip(&keys).enumerate() {
        let document_id = locator["document_id"].as_str().unwrap_or_default();
        match vectors.documents.get(key) {
            Some(text) if is_active_owner(roots, root, &text.owner) => loaded.push(Loaded {
                element,
                document_id,
                text,
                document: None,
            }),
            Some(_) => return Err(invalid_record(element)),
            None => missing.push(index),
        }
    }
    if missing.is_empty() {
        return Ok(loaded);
    }
    let artifacts = records::read_indexed_bodies(context, missing.iter().map(|i| chunk[*i].0))?;
    let owners = artifacts
        .iter()
        .filter_map(|row| {
            Some((
                row["artifact_id"].as_str()?,
                row["semantic_element_id"].as_str()?,
            ))
        })
        .collect::<HashMap<_, _>>();
    let decoder = records::Decoder::new(&artifacts, roots);
    for index in missing {
        let (element, locator) = chunk[index];
        let owner = locator["artifact_id"]
            .as_str()
            .and_then(|id| owners.get(id));
        let (Some(document), Some(owner)) = (decoder.decode(element)?, owner) else {
            return Err(invalid_record(element));
        };
        let text = Arc::new(DocumentText::new(&document, owner));
        vectors
            .documents
            .insert(&keys[index], text.clone(), text.heap_bytes());
        loaded.push(Loaded {
            element,
            document_id: locator["document_id"].as_str().unwrap_or_default(),
            text,
            document: Some(document),
        });
    }
    Ok(loaded)
}

/// Decodes the returned warm winners together, against the roots read with their elements.
fn hydrate_warm_hits(scan: &mut Scan, context: &mut PluginContext<'_>) -> Result<(), PluginError> {
    let artifacts = records::read_indexed_bodies(
        context,
        scan.hits
            .iter()
            .filter(|hit| hit.document.is_none())
            .map(|hit| &hit.element),
    )?;
    let decoder = records::Decoder::new(&artifacts, &scan.roots);
    for hit in scan.hits.iter_mut().filter(|hit| hit.document.is_none()) {
        hit.document = decoder.decode(&hit.element)?;
    }
    Ok(())
}

fn is_active_owner(roots: &[Value], project_root: &str, owner: &str) -> bool {
    roots
        .iter()
        .any(|root| root["project_root"] == project_root && root["semantic_element_id"] == owner)
}

fn invalid_record(element: &Value) -> PluginError {
    super::invalid(
        "invalid_document_record",
        &element["semantic_element_id"].to_string(),
        "a document body owned by this project's active document root",
    )
}
