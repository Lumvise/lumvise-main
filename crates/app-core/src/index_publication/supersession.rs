//! Owns audited replacement of frozen source intent made impossible by approved loss recovery.
//! Source checkout may supersede impossible recovery or oversized unaccepted intent; pages stay immutable.
use super::*;
use lumvise_db_core::{SemanticRecordRef, SemanticRevisionRecordHeader};
use std::collections::{BTreeMap, BTreeSet};

impl IndexPublicationJournal {
    pub(super) fn supersede_oversized_pending(
        &self,
        publication: &FrozenIndexPublication,
        sends_the_rest: bool,
        control: &InvocationControl,
    ) -> Result<bool> {
        let first = sends_the_rest && self.oversized_first_acceptance(publication, control)?;
        if !(first || oversized_incremental(publication)?)
            || self
                .recovered_publication(&publication.operation_id, control)?
                .is_some()
        {
            return Ok(false);
        }
        if first && !self.project_was_accepted(&publication.partition(), control)? {
            // No commit to name: the integrity inspection needs a project that exists.
            self.commit_oversized_supersession(publication, 0, control)?;
            return Ok(true);
        }
        let Some(commit) = self.unaccepted_recovery_commit(&publication.operation_id, control)?
        else {
            return Ok(false);
        };
        self.require_unchanged_producer(publication, control)?;
        self.require_same_unaccepted_commit(&publication.operation_id, commit, control)?;
        self.commit_oversized_supersession(publication, commit, control)?;
        Ok(true)
    }

    /// A first import frozen whole, before it was divided or by an older version, could never finish.
    fn oversized_first_acceptance(
        &self,
        publication: &FrozenIndexPublication,
        control: &InvocationControl,
    ) -> Result<bool> {
        Ok(publication.batch.semantic_elements.len()
            > source_projection::INCREMENTAL_PUBLICATION_ELEMENT_CAP
            && publication.batch.replace_paths.is_empty()
            && publication.inventory.len() > 1
            && self
                .rows
                .scan::<CheckpointPath>("path/", control)?
                .is_empty())
    }

    fn require_unchanged_producer(
        &self,
        publication: &FrozenIndexPublication,
        control: &InvocationControl,
    ) -> Result<()> {
        let base = publication
            .observation()?
            .producer_base
            .as_ref()
            .ok_or_else(|| {
                invalid_checkpoint(&publication.operation_id, "an incremental producer base")
            })?;
        let observed = self.observe_recovered_scope(&publication.partition(), control)?;
        // Before the first acceptance there is no pin, which counts as generation 0.
        let pinned = observed
            .producer
            .as_ref()
            .map_or(0, |producer| producer.selection.generation);
        if self.header(control)?.producer_generation != base.expected_generation
            || pinned != base.expected_generation
        {
            return Err(invalid_checkpoint(
                &publication.operation_id,
                format!(
                    "unchanged producer generation {} before oversized supersession",
                    base.expected_generation
                ),
            ));
        }
        Ok(())
    }

    fn commit_oversized_supersession(
        &self,
        publication: &FrozenIndexPublication,
        commit: i64,
        control: &InvocationControl,
    ) -> Result<()> {
        self.commit_source_supersession(
            publication,
            RecoveredSourceSupersession {
                operation_id: publication.operation_id.clone(),
                frozen_digest: pending::publication_digest(publication)?,
                inspected_commit_version: commit,
                blocked_headers: vec![],
                scoped_conflict: None,
            },
            control,
        )
    }

    pub(super) fn require_not_superseded(
        &self,
        operation: &str,
        control: &InvocationControl,
    ) -> Result<()> {
        if self
            .rows
            .get::<RecoveredSourceSupersession>(&audit_key(operation), control)?
            .is_some()
        {
            return Err(invalid_checkpoint(
                operation,
                "a new operation ID after audited source supersession",
            ));
        }
        Ok(())
    }

    /// Clears only impossible unaccepted intent; accepted work always retains its ordinary replay path.
    /// Example: after recovery, preserve a frozen request's pages and let checkout scan a new operation.
    pub(super) fn supersede_recovered_pending(
        &self,
        publication: &FrozenIndexPublication,
        unavailable: &[SemanticRevisionRecordHeader],
        control: &InvocationControl,
    ) -> Result<bool> {
        let blocked_headers = self.blocked_recovery_headers(publication, unavailable)?;
        if blocked_headers.is_empty() {
            return self.supersede_stale_recovered_pending(publication, unavailable, control);
        }
        let Some(commit) = self.unaccepted_recovery_commit(&publication.operation_id, control)?
        else {
            return Ok(false);
        };
        let audit = RecoveredSourceSupersession {
            operation_id: publication.operation_id.clone(),
            frozen_digest: pending::publication_digest(publication)?,
            inspected_commit_version: commit,
            blocked_headers,
            scoped_conflict: None,
        };
        self.commit_source_supersession(publication, audit, control)?;
        Ok(true)
    }

    fn blocked_recovery_headers(
        &self,
        publication: &FrozenIndexPublication,
        unavailable: &[SemanticRevisionRecordHeader],
    ) -> Result<Vec<SemanticRevisionRecordHeader>> {
        let references = external_frozen_references(publication);
        let scope = publication.partition();
        let mut blocked = BTreeMap::new();
        for header in unavailable {
            if !references.contains(&header.record) || !owned_external_header(header, &scope) {
                continue;
            }
            retain_recovered_header(&mut blocked, header)?;
        }
        Ok(blocked.into_values().collect())
    }

    pub(super) fn unaccepted_recovery_commit(
        &self,
        operation: &str,
        control: &InvocationControl,
    ) -> Result<Option<i64>> {
        let Some(report) = self.inspect_recovery_for_supersession(operation, control)? else {
            return Ok(None);
        };
        validate_recovered_observation(
            &report,
            &self.binding.project_id,
            &self.project_root,
            operation,
        )?;
        unaccepted_commit(&report, operation)
    }

    fn inspect_recovery_for_supersession(
        &self,
        operation: &str,
        control: &InvocationControl,
    ) -> Result<Option<lumvise_db_core::SemanticRevisionIntegrityReport>> {
        let result = match self.semantic(
            SemanticOperation::InspectRevisionIntegrity {
                project_root: self.project_root.clone(),
                publication_operation_id: Some(operation.into()),
            },
            control,
        ) {
            Ok(result) => result,
            Err(error) => {
                // Inspection must not prevent the ordinary accepted-receipt replay fast path.
                tracing::warn!(event = "source_supersession_inspection_failed", operation_id = operation, error = %error);
                return Ok(None);
            }
        };
        let SemanticResult::RevisionIntegrity(report) = result else {
            return Err(invalid_checkpoint(
                operation,
                "a guarded recovery and publication observation",
            ));
        };
        Ok(Some(report))
    }

    pub(super) fn commit_source_supersession(
        &self,
        publication: &FrozenIndexPublication,
        audit: RecoveredSourceSupersession,
        control: &InvocationControl,
    ) -> Result<()> {
        let original = self.header(control)?;
        let key = audit_key(&audit.operation_id);
        let previous: Option<RecoveredSourceSupersession> = self.rows.get(&key, control)?;
        if let Some(previous) = previous {
            return verify_existing_supersession(&original, &previous, &audit);
        }
        self.require_unchanged_frozen(publication, &original, &audit, control)?;
        self.write_source_supersession(&original, &key, &audit, control)
    }

    fn require_unchanged_frozen(
        &self,
        publication: &FrozenIndexPublication,
        original: &CheckpointHeader,
        audit: &RecoveredSourceSupersession,
        control: &InvocationControl,
    ) -> Result<()> {
        require_exact_pending(original, audit)?;
        if self.pending(control)?.as_ref() != Some(publication) {
            return Err(invalid_checkpoint(
                &audit.operation_id,
                "the unchanged complete frozen request before supersession",
            ));
        }
        Ok(())
    }

    fn write_source_supersession(
        &self,
        original: &CheckpointHeader,
        key: &str,
        audit: &RecoveredSourceSupersession,
        control: &InvocationControl,
    ) -> Result<()> {
        let mut next = original.clone();
        next.pending = None;
        self.rows.apply(
            vec![
                self.rows.require(Some(original))?,
                self.rows
                    .require_value::<RecoveredSourceSupersession>(key, None)?,
                self.rows.put(key, audit)?,
                self.rows.put("header", &next)?,
            ],
            control,
        )
    }
}

fn oversized_incremental(publication: &FrozenIndexPublication) -> Result<bool> {
    Ok(publication.batch.semantic_elements.len()
        > source_projection::INCREMENTAL_PUBLICATION_ELEMENT_CAP
        && publication
            .observation()?
            .producer_base
            .as_ref()
            .is_some_and(|base| base.expected_generation > 0)
        && publication.inventory.len() > 1
        && splittable(&publication.batch.replace_paths))
}

// Only several independent replace scopes can be re-chunked; a provider-wide replacement (no
// paths) or one directory scope with its subtree would be frozen again unchanged.
fn splittable(replace_paths: &[String]) -> bool {
    let scopes: std::collections::BTreeSet<&str> = replace_paths
        .iter()
        .map(|path| path.trim_end_matches('/'))
        .collect();
    scopes
        .iter()
        .filter(|scope| {
            !scope
                .match_indices('/')
                .any(|(end, _)| scopes.contains(&scope[..end]))
        })
        .nth(1)
        .is_some()
}

fn retain_recovered_header(
    blocked: &mut BTreeMap<SemanticRecordRef, SemanticRevisionRecordHeader>,
    header: &SemanticRevisionRecordHeader,
) -> Result<()> {
    let absence = header.payload_absence().ok_or_else(|| {
        invalid_checkpoint(
            &header.record.record_id,
            "an acknowledged unavailable exact source revision",
        )
    })?;
    header
        .clone()
        .restore(absence)
        .map_err(lumvise_db_core::DbError::from)?;
    if blocked
        .insert(header.record.clone(), header.clone())
        .is_some_and(|old| old != *header)
    {
        return Err(invalid_checkpoint(
            &header.record.record_id,
            "identical recovery metadata across source selections",
        ));
    }
    Ok(())
}

fn unaccepted_commit(
    report: &lumvise_db_core::SemanticRevisionIntegrityReport,
    operation: &str,
) -> Result<Option<i64>> {
    if report
        .publication_inspection
        .as_ref()
        .is_some_and(|inspected| inspected.accepted.is_some())
    {
        return Ok(None);
    }
    if !report.missing_records.is_empty() {
        return Err(invalid_checkpoint(
            operation,
            "no unacknowledged missing bodies before source supersession",
        ));
    }
    Ok(Some(report.commit_version))
}

fn external_frozen_references(publication: &FrozenIndexPublication) -> BTreeSet<SemanticRecordRef> {
    let elements = &publication.batch.semantic_elements;
    let incoming: BTreeSet<_> = elements
        .iter()
        .map(|element| SemanticRecordRef::element(&element.semantic_element_id))
        .collect();
    let edges = publication
        .batch
        .semantic_relationships
        .iter()
        .flat_map(|edge| {
            std::iter::once(edge.source_element_id.as_str())
                .chain(edge.target_element_id.as_deref())
        })
        .map(SemanticRecordRef::element);
    let parents = elements
        .iter()
        .filter_map(|element| element.parent_element_id.as_deref())
        .map(SemanticRecordRef::element);
    edges
        .chain(parents)
        .chain(
            elements
                .iter()
                .flat_map(|element| element.revision_dependencies.clone()),
        )
        .filter(|record| !incoming.contains(record))
        .collect()
}

fn owned_external_header(
    header: &SemanticRevisionRecordHeader,
    scope: &lumvise_db_core::SemanticPartition,
) -> bool {
    header.unavailable.is_some()
        && header.element_scope.as_ref().is_some_and(|owner| {
            owner.provider_instance_id == scope.provider_instance_id
                && !scope.contains_path(&owner.path)
        })
}

fn validate_recovered_observation(
    report: &lumvise_db_core::SemanticRevisionIntegrityReport,
    project: &str,
    root: &str,
    operation: &str,
) -> Result<()> {
    if report.project_id != project
        || report.project_root != root
        || report
            .publication_inspection
            .as_ref()
            .is_none_or(|observed| observed.operation_id != operation)
    {
        return Err(invalid_checkpoint(
            operation,
            "the same recovered project, no unacknowledged missing bodies, and exact publication inspection",
        ));
    }
    Ok(())
}

fn require_exact_pending(
    header: &CheckpointHeader,
    audit: &RecoveredSourceSupersession,
) -> Result<()> {
    if header.last_acknowledged_operation.as_deref() == Some(&audit.operation_id)
        || header.pending.as_ref().is_none_or(|pending| {
            !pending.ready
                || pending.operation_id != audit.operation_id
                || pending.digest != audit.frozen_digest
        })
    {
        return Err(invalid_checkpoint(
            &audit.operation_id,
            "the identical ready unacknowledged source operation",
        ));
    }
    Ok(())
}

fn verify_existing_supersession(
    header: &CheckpointHeader,
    previous: &RecoveredSourceSupersession,
    requested: &RecoveredSourceSupersession,
) -> Result<()> {
    if previous.operation_id != requested.operation_id
        || previous.frozen_digest != requested.frozen_digest
        || previous.blocked_headers != requested.blocked_headers
        || previous.scoped_conflict != requested.scoped_conflict
        || header.pending.is_some()
    {
        return Err(invalid_checkpoint(
            &requested.operation_id,
            "the same completed supersession with no replacement pending operation",
        ));
    }
    Ok(())
}

fn audit_key(operation: &str) -> String {
    format!("superseded/{operation}")
}
