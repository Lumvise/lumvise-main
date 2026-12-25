//! Which saved history a project can lose without losing any content.
use crate::selection_history::validate_history_step;
use crate::*;
use std::collections::BTreeSet;

/// One bounded step of deleting saves that selected exactly what was selected before.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SemanticUnchangedHistoryBatch {
    /// Receipts to delete, by operation ID. They go before the generations that identify them.
    pub operations: Vec<String>,
    /// Selection IDs with the generations to delete.
    pub generations: Vec<(String, i64)>,
    /// Kept deltas that follow a deleted generation and now say so; store them with the deletion.
    pub marked: Vec<SemanticRevisionSelectionDelta>,
    /// Receipts and generations left after this batch.
    pub remaining: usize,
}

impl SemanticRevisionState {
    /// Plans the next deletion of at most `limit` receipts or generations that changed nothing. The first and
    /// the newest generation of a selection, a new source anchor and a receipt with revision links always stay,
    /// and no generation changes its number.
    /// Example: `state.unchanged_history_batch(20_000).generations` is empty once nothing is left.
    pub fn unchanged_history_batch(&self, limit: usize) -> SemanticUnchangedHistoryBatch {
        let mut history = self.selection_history.iter().collect::<Vec<_>>();
        history.sort_by_key(|delta| (&delta.selection.selection_id, delta.selection.generation));
        let unchanged = history
            .windows(3)
            .filter(|row| changes_nothing(row[0], row[1], row[2]))
            .map(|row| generation_key(&row[1].selection))
            .collect::<BTreeSet<_>>();
        let mut operations = self
            .accepted_operations
            .iter()
            .map(|operation| &operation.receipt)
            .filter(|receipt| {
                receipt.revision_links.is_empty()
                    && std::iter::once(&receipt.selection)
                        .chain(&receipt.producer_base)
                        .all(|selection| unchanged.contains(&generation_key(selection)))
            })
            .map(|receipt| receipt.operation_id.clone())
            .collect::<Vec<_>>();
        let total = operations.len() + unchanged.len();
        if !operations.is_empty() {
            operations.truncate(limit);
            return SemanticUnchangedHistoryBatch {
                remaining: total - operations.len(),
                operations,
                ..Default::default()
            };
        }
        let generations = unchanged.into_iter().take(limit).collect::<BTreeSet<_>>();
        let marked = marked_followers(&history, &generations);
        SemanticUnchangedHistoryBatch {
            operations,
            remaining: total - generations.len(),
            generations: generations
                .into_iter()
                .map(|(id, generation)| (id.to_owned(), generation))
                .collect(),
            marked,
        }
    }
}

fn marked_followers(
    history: &[&SemanticRevisionSelectionDelta],
    deleted: &BTreeSet<(&str, i64)>,
) -> Vec<SemanticRevisionSelectionDelta> {
    let mut marked = vec![];
    let mut kept = 0;
    let mut gap = false;
    for delta in history {
        if deleted.contains(&generation_key(&delta.selection)) {
            gap = true;
            continue;
        }
        if gap {
            marked.push(SemanticRevisionSelectionDelta {
                unchanged_since: Some(kept),
                ..(*delta).clone()
            });
        }
        gap = false;
        kept = delta.selection.generation;
    }
    marked
}

/// Damaged neighbours are never touched: deleting beside a lost generation would hide the loss.
fn changes_nothing(
    previous: &SemanticRevisionSelectionDelta,
    delta: &SemanticRevisionSelectionDelta,
    next: &SemanticRevisionSelectionDelta,
) -> bool {
    let mut selection = previous.selection.clone();
    selection.generation = delta.selection.generation;
    selection == delta.selection
        && next.selection.selection_id == delta.selection.selection_id
        && delta.added_records.is_empty()
        && delta.removed_records.is_empty()
        && delta.added_connection_ids.is_empty()
        && delta.removed_connection_ids.is_empty()
        && validate_history_step(previous.selection.generation, delta).is_ok()
        && validate_history_step(delta.selection.generation, next).is_ok()
}

fn generation_key(selection: &SemanticRevisionSelection) -> (&str, i64) {
    (&selection.selection_id, selection.generation)
}
