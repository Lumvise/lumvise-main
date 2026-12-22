//! Compact semantic element lookup by name. GraphStore owns
//! cache lifetime; callers hydrate only selected semantic records.

use super::graph_rows::value_string;
use crate::local::grafeo::committed_columns::CommittedPropertyRows;
use crate::local::grafeo::graph_reads::{CommittedGraph, GrafeoResult, read_in_chunks};
use crate::{DbError, Result, SemanticElementNameQuery};
use grafeo::{GrafeoDB, NodeId, Value};
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Ids read and indexed per step, so a build holds one chunk of property rows, not all of them.
const BUILD_CHUNK: usize = 4096;

#[derive(Default)]
pub(super) struct SemanticElementLookup {
    revision: Option<u64>,
    index: SemanticElementIndex,
    scope_counts: HashMap<(String, bool), (u64, usize)>,
}

impl SemanticElementLookup {
    pub(super) fn select(
        &mut self,
        graph: &GrafeoDB,
        revision: u64,
        project_root: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<NodeId>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.ensure_current(graph, revision)?;
        Ok(self
            .index
            .search(project_root, &SemanticElementNameQuery::new(query), limit))
    }
}

impl SemanticElementLookup {
    pub(super) fn scope_count(
        &mut self,
        graph: &GrafeoDB,
        revision: u64,
        project_root: &str,
        include_inactive: bool,
    ) -> Result<usize> {
        let key = (project_root.to_owned(), include_inactive);
        if let Some((cached_revision, count)) = self
            .scope_counts
            .get(&key)
            .filter(|(cached_revision, _)| *cached_revision == revision)
        {
            debug_assert_eq!(*cached_revision, revision);
            return Ok(*count);
        }
        let count =
            super::graph_rows::project_member_ids(graph, project_root, include_inactive)?.len();
        self.scope_counts.insert(key, (revision, count));
        Ok(count)
    }

    fn ensure_current(&mut self, graph: &GrafeoDB, revision: u64) -> Result<()> {
        if self.revision == Some(revision) {
            return Ok(());
        }
        // Dropping the old index first keeps one index resident during a build; a failed
        // build must not leave the dropped index's revision marked current.
        self.revision = None;
        self.index = SemanticElementIndex::default();
        self.index = SemanticElementIndex::from_graph(graph)?;
        self.revision = Some(revision);
        Ok(())
    }
}

#[derive(Default)]
struct SemanticElementIndex {
    entries: Vec<IndexedSemanticElement>,
    names: SubstringPostings,
    identifiers: SubstringPostings,
}

struct IndexedSemanticElement {
    node_id: NodeId,
    project_root: Arc<str>,
    semantic_id: Box<str>,
    /// Only when lowercasing changes the id.
    normalized_id: Option<Box<str>>,
    normalized_name: Box<str>,
}

impl SemanticElementIndex {
    fn from_graph(graph: &GrafeoDB) -> Result<Self> {
        let snapshot = graph.committed_snapshot()?;
        let ids = snapshot
            .nodes_by_label("SemanticElement", snapshot.view())
            .db()?;
        let mut roots = HashMap::new();
        let mut index = Self::default();
        for chunk in ids.chunks(BUILD_CHUNK) {
            for entry in Self::read_entries(&snapshot, chunk, &mut roots)? {
                index.insert(entry)?;
            }
        }
        index.entries.shrink_to_fit();
        for postings in [&mut index.names, &mut index.identifiers] {
            postings.trigrams.values_mut().for_each(Vec::shrink_to_fit);
            postings.trigrams.shrink_to_fit();
        }
        Ok(index)
    }

    fn read_entries(
        snapshot: &grafeo::Snapshot,
        ids: &[NodeId],
        roots: &mut HashMap<String, Arc<str>>,
    ) -> Result<Vec<IndexedSemanticElement>> {
        let keys = [
            "project_root",
            "semantic_element_id",
            "name",
            "lifecycle",
            "semantic_source_id",
            "path",
            "element_kind",
        ]
        .map(Into::into);
        let rows = read_in_chunks(ids, |chunk| {
            snapshot.node_properties_selective_batch(chunk, &keys, snapshot.view())
        })
        .db()?
        .committed_nodes(snapshot, ids)?;
        Ok(ids
            .iter()
            .zip(rows)
            .filter_map(|(node_id, row)| {
                IndexedSemanticElement::from_properties(*node_id, roots, |key| row.get(key))
            })
            .collect())
    }

    fn insert(&mut self, entry: IndexedSemanticElement) -> Result<()> {
        let ordinal = u32::try_from(self.entries.len()).map_err(|_| {
            DbError::invalid_value(
                self.entries.len().to_string(),
                "an element count that fits a u32 ordinal",
            )
        })?;
        self.names.insert(&entry.normalized_name, ordinal);
        self.identifiers.insert(entry.normalized_id(), ordinal);
        self.entries.push(entry);
        Ok(())
    }

    fn search(
        &self,
        project_root: Option<&str>,
        query: &SemanticElementNameQuery,
        limit: usize,
    ) -> Vec<NodeId> {
        let candidates = self.candidate_indices(query);
        let mut ranked = candidates
            .into_iter()
            .filter_map(|ordinal| {
                let entry = &self.entries[ordinal as usize];
                if project_root.is_some_and(|root| root != &*entry.project_root) {
                    return None;
                }
                let score = query.score(&entry.normalized_name, entry.normalized_id());
                (score > 0).then_some((Reverse(score), &*entry.semantic_id, entry.node_id))
            })
            .collect::<Vec<_>>();
        if ranked.len() > limit {
            ranked.select_nth_unstable_by(limit, |a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
            ranked.truncate(limit);
        }
        ranked.sort_unstable_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        ranked.into_iter().map(|(_, _, node_id)| node_id).collect()
    }

    fn candidate_indices(&self, query: &SemanticElementNameQuery) -> HashSet<u32> {
        let terms =
            std::iter::once(query.normalized()).chain(query.tokens().iter().map(String::as_str));
        // One term no trigram narrows makes every entry a candidate.
        let narrowed = std::iter::once(self.identifiers.candidates(query.normalized()))
            .chain(terms.map(|term| self.names.candidates(term)))
            .collect::<Option<Vec<_>>>();
        match narrowed {
            Some(postings) => postings.into_iter().flatten().copied().collect(),
            // `insert` rejects ordinals above u32::MAX, so this cast cannot wrap.
            None => (0..self.entries.len())
                .map(|ordinal| ordinal as u32)
                .collect(),
        }
    }
}

impl IndexedSemanticElement {
    fn new(node_id: NodeId, project_root: Arc<str>, semantic_id: String, name: &str) -> Self {
        let normalized_id = semantic_id.to_ascii_lowercase();
        Self {
            node_id,
            project_root,
            normalized_id: (normalized_id != semantic_id).then(|| normalized_id.into()),
            semantic_id: semantic_id.into(),
            normalized_name: name.to_ascii_lowercase().into(),
        }
    }

    fn normalized_id(&self) -> &str {
        self.normalized_id.as_deref().unwrap_or(&self.semantic_id)
    }

    fn from_properties<'a>(
        node_id: NodeId,
        roots: &mut HashMap<String, Arc<str>>,
        property: impl Fn(&str) -> Option<&'a Value>,
    ) -> Option<Self> {
        // An inactive element is never returned, so it stays out of the index.
        if property("lifecycle").and_then(value_string).as_deref() == Some("inactive") {
            return None;
        }
        for key in ["semantic_source_id", "path", "element_kind"] {
            property(key).and_then(value_string)?;
        }
        let semantic_id = property("semantic_element_id").and_then(value_string)?;
        let project_root = property("project_root").and_then(value_string)?;
        let name = property("name").and_then(value_string)?;
        let project_root = roots
            .entry(project_root)
            .or_insert_with_key(|root| root.as_str().into())
            .clone();
        Some(Self::new(node_id, project_root, semantic_id, &name))
    }
}

#[derive(Default)]
struct SubstringPostings {
    trigrams: HashMap<[u8; 3], Vec<u32>>,
}

impl SubstringPostings {
    fn insert(&mut self, text: &str, ordinal: u32) {
        for bytes in text.as_bytes().windows(3) {
            let posting = self
                .trigrams
                .entry([bytes[0], bytes[1], bytes[2]])
                .or_default();
            // Entries arrive in ordinal order, so the tail deduplicates repeated
            // grams without allocating a temporary hash table for every name/id.
            if posting.last() != Some(&ordinal) {
                posting.push(ordinal);
            }
        }
    }

    /// `None` when no trigram narrows `term` (under three bytes): every entry is a candidate.
    fn candidates(&self, term: &str) -> Option<&[u32]> {
        let mut shortest: Option<&[u32]> = None;
        for bytes in term.as_bytes().windows(3) {
            let Some(posting) = self.trigrams.get(&[bytes[0], bytes[1], bytes[2]]) else {
                return Some(&[]);
            };
            if shortest.is_none_or(|shortest| posting.len() < shortest.len()) {
                shortest = Some(posting);
            }
        }
        shortest
    }
}

#[cfg(test)]
mod tests;
