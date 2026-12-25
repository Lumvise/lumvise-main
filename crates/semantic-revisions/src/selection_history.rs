//! Membership history owns exact source-anchor reconstruction, independently of retained bodies.
use crate::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// One accepted membership change; unchanged records and connections have no history payload.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SemanticRevisionSelectionDelta {
    pub selection: SemanticRevisionSelection,
    pub previous_generation: i64,
    pub commit_version: i64,
    pub added_records: Vec<SemanticRecordRef>,
    pub removed_records: Vec<SemanticRecordRef>,
    pub added_connection_ids: Vec<String>,
    pub removed_connection_ids: Vec<String>,
    /// Generations after this one and before the delta may be missing: they changed nothing and were
    /// deleted on purpose. Any other missing generation is damage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unchanged_since: Option<i64>,
}

impl SemanticRevisionSelectionDelta {
    /// Captures only changed membership. Example: `SemanticRevisionSelectionDelta::between(None, &head, 1)`.
    pub fn between(
        previous: Option<&SemanticRevisionSelectionState>,
        next: &SemanticRevisionSelectionState,
        commit_version: i64,
    ) -> Self {
        let (old_records, old_connections) = previous.map_or((&[][..], &[][..]), |head| {
            (&head.records, &head.connection_ids)
        });
        Self {
            selection: next.selection.clone(),
            previous_generation: previous.map_or(0, |head| head.selection.generation),
            commit_version,
            added_records: additions(old_records, &next.records),
            removed_records: additions(&next.records, old_records),
            added_connection_ids: additions(old_connections, &next.connection_ids),
            removed_connection_ids: additions(&next.connection_ids, old_connections),
            unchanged_since: None,
        }
    }

    /// Reconstructs exact membership without hydrating bodies. Example: `delta.apply_to(None)?` for the seed.
    pub fn apply_to(
        &self,
        previous: Option<&SemanticRevisionSelectionState>,
    ) -> SemanticRevisionResult<SemanticRevisionSelectionState> {
        let generation = previous.map_or(0, |head| head.selection.generation);
        validate_generation(generation, self)?;
        let (records, connections) = previous.map_or((&[][..], &[][..]), |head| {
            (&head.records, &head.connection_ids)
        });
        Ok(SemanticRevisionSelectionState {
            selection: self.selection.clone(),
            records: changed_membership(records, &self.added_records, &self.removed_records)?,
            connection_ids: changed_membership(
                connections,
                &self.added_connection_ids,
                &self.removed_connection_ids,
            )?,
        })
    }
}

impl SemanticRevisionState {
    /// Reconstructs an exact historical selection, including IDs whose payloads were pruned.
    /// A deleted generation that changed nothing answers with the kept one before it.
    /// Example: `state.selection_at_generation("working", 3)?`.
    pub fn selection_at_generation(
        &self,
        selection_id: &str,
        generation: i64,
    ) -> SemanticRevisionResult<Option<SemanticRevisionSelectionState>> {
        let mut history = self
            .selection_history
            .iter()
            .filter(|delta| {
                delta.selection.selection_id == selection_id
                    && delta.selection.generation <= generation
            })
            .collect::<Vec<_>>();
        history.sort_by_key(|delta| delta.selection.generation);
        // One membership changes in place: a copy per generation costs versions times project size.
        let (mut records, mut connections) = (BTreeSet::new(), BTreeSet::new());
        let mut reached = 0;
        for delta in &history {
            validate_history_step(reached, delta)?;
            reached = delta.selection.generation;
            change_membership(&mut records, &delta.added_records, &delta.removed_records)?;
            change_membership(
                &mut connections,
                &delta.added_connection_ids,
                &delta.removed_connection_ids,
            )?;
        }
        let known = reached == generation
            || self
                .selection_history
                .iter()
                .filter(|delta| {
                    delta.selection.selection_id == selection_id
                        && delta.selection.generation > generation
                })
                .min_by_key(|delta| delta.selection.generation)
                .is_some_and(|next| validate_history_step(reached, next).is_ok());
        Ok(history
            .last()
            .filter(|_| known)
            .map(|delta| SemanticRevisionSelectionState {
                selection: delta.selection.clone(),
                records: records.into_iter().cloned().collect(),
                connection_ids: connections.into_iter().cloned().collect(),
            }))
    }

    /// Finds indexed clean source content instead of minting another revision of an old checkout.
    /// Example: `state.selection_for_source_anchor("working", &anchor)?`.
    pub fn selection_for_source_anchor(
        &self,
        selection_id: &str,
        anchor: &SemanticSourceAnchor,
    ) -> SemanticRevisionResult<Option<SemanticRevisionSelectionState>> {
        if anchor.dirty {
            return Err(SemanticRevisionError::invalid_value(
                &anchor.revision,
                "a clean source anchor",
            ));
        }
        let generation = self
            .selection_history
            .iter()
            .filter(|delta| {
                delta.selection.selection_id == selection_id
                    && delta.selection.source_anchor.as_ref() == Some(anchor)
            })
            .map(|delta| delta.selection.generation)
            .max();
        generation.map_or(Ok(None), |generation| {
            self.selection_at_generation(selection_id, generation)
        })
    }
}

fn additions<T: Ord + Clone>(old: &[T], new: &[T]) -> Vec<T> {
    let old = old.iter().collect::<BTreeSet<_>>();
    new.iter()
        .filter(|member| !old.contains(member))
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn changed_membership<T: Ord + Clone + std::fmt::Debug>(
    previous: &[T],
    added: &[T],
    removed: &[T],
) -> SemanticRevisionResult<Vec<T>> {
    let mut members = previous.iter().collect::<BTreeSet<_>>();
    change_membership(&mut members, added, removed)?;
    Ok(members.into_iter().cloned().collect())
}

fn change_membership<'a, T: Ord + std::fmt::Debug>(
    members: &mut BTreeSet<&'a T>,
    added: &'a [T],
    removed: &[T],
) -> SemanticRevisionResult<()> {
    for member in removed {
        validate_membership_change(member, members.remove(member), false)?;
    }
    for member in added {
        validate_membership_change(member, !members.insert(member), true)?;
    }
    Ok(())
}

/// Accepts `delta` after the kept generation `reached`, across generations deleted on purpose.
pub(crate) fn validate_history_step(
    reached: i64,
    delta: &SemanticRevisionSelectionDelta,
) -> SemanticRevisionResult<()> {
    let deleted = reached < delta.previous_generation
        && delta
            .unchanged_since
            .is_some_and(|kept| (1..=reached).contains(&kept));
    let previous = if deleted {
        delta.previous_generation
    } else {
        reached
    };
    validate_generation(previous, delta)
}

pub(crate) fn validate_generation(
    previous: i64,
    delta: &SemanticRevisionSelectionDelta,
) -> SemanticRevisionResult<()> {
    if previous != delta.previous_generation
        || previous.checked_add(1) != Some(delta.selection.generation)
    {
        return Err(SemanticRevisionError::invalid_value(
            format!("{}:{previous}", delta.selection.selection_id),
            format!(
                "contiguous membership history before generation {}",
                delta.selection.generation
            ),
        ));
    }
    Ok(())
}

pub(crate) fn validate_membership_change(
    member: &impl std::fmt::Debug,
    present: bool,
    adding: bool,
) -> SemanticRevisionResult<()> {
    if present == adding {
        return Err(SemanticRevisionError::invalid_value(
            format!("{member:?}"),
            if adding {
                "a newly selected member to add"
            } else {
                "a previously selected member to remove"
            },
        ));
    }
    Ok(())
}
