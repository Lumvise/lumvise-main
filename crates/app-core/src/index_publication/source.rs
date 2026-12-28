//! The common producer lifecycle: resolve a source, observe before parsing, freeze and acknowledge.
use super::*;
use lumvise_contracts::{IndexBatchRequest, SemanticSourceUpsert};
use lumvise_db_core::{
    RelationalPersistence, SemanticPartition, SemanticRecordKind, SemanticRecordRef,
    SemanticRevisionPublicationReceipt, SemanticRevisionRecordHeader,
};
use lumvise_project_indexer::BinaryFiles;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Mutex,
};

const SETTLED_SCAN_KEY: &str = "settled-scan";
const BINARY_FILES_KEY: &str = "binary-files";

pub(crate) struct IndexSourceCheckout {
    journal: IndexPublicationJournal,
    source: SemanticSourceUpsert,
    /// While changes over the size limit wait: the paths that had their turn, so that others go first.
    sent: Mutex<BTreeSet<String>>,
}

pub(crate) struct IndexSourceBase {
    generation: Option<i64>,
    invalidated_records: BTreeMap<SemanticRecordRef, String>,
    recovery_observation: Option<super::recovery_observation::RecoveredSourceObservation>,
    pub(crate) invalidated_paths: BTreeSet<String>,
    pub(crate) token: String,
    pub(crate) requires_full_scan: bool,
}

impl IndexSourceCheckout {
    /// App-owned jobs bound each persistence call independently of CPU preparation.
    /// Example: `IndexSourceCheckout::open(... )?.for_background_job()`.
    pub(crate) fn for_background_job(mut self) -> Self {
        self.journal.use_app_owned_invocations();
        self
    }

    /// Resolves a logical source before parsing; checkout paths stay client-local identities.
    /// Example: open two physical roots against one project route with separate client IDs.
    pub(crate) fn open(
        semantic: Arc<dyn SemanticPersistence>,
        relational: Arc<dyn RelationalPersistence>,
        client: &str,
        root: &Path,
        project_root: &str,
        provider: &str,
        control: &InvocationControl,
    ) -> Result<Self> {
        let binding = super::source_binding::resolve(
            semantic.as_ref(),
            relational.clone(),
            client,
            root,
            project_root,
            provider,
            control,
        )?;
        let source = SemanticSourceUpsert {
            semantic_source_id: binding.semantic_source_id.clone(),
            kind: "filesystem".into(),
            name: "Project source".into(),
            root_path: None,
            root_uri: format!(
                "lumvise://projects/{}/sources/filesystem",
                binding.project_id
            ),
        };
        Ok(Self {
            journal: IndexPublicationJournal::new(
                semantic,
                relational,
                binding,
                project_root.into(),
            )?,
            source,
            sent: Mutex::default(),
        })
    }

    /// The shared identity to inject into ProjectIndexer before producing IDs.
    /// Example: pass this descriptor to SemanticIndexProjection::with_source.
    pub(crate) fn source(&self) -> &SemanticSourceUpsert {
        &self.source
    }

    /// Captures the durable base before filesystem parsing; an unknown base needs verified attachment.
    /// Example: retain this value across prepare/project and pass it to freeze_batch.
    pub(crate) fn before_scan(&self, control: &InvocationControl) -> Result<IndexSourceBase> {
        self.journal.rows.ensure(control)?;
        let header = self
            .journal
            .rows
            .get::<CheckpointHeader>("header", control)?;
        let invalidated_records = self.unavailable_element_records(control)?;
        let invalidated_paths = invalidated_records
            .values()
            .cloned()
            .collect::<BTreeSet<_>>();
        let recovery_observation =
            self.checkpoint_recovery_observation(header.as_ref(), &invalidated_records, control)?;
        Ok(IndexSourceBase {
            token: self.scan_token(
                header.as_ref(),
                &invalidated_records,
                recovery_observation.as_ref(),
            )?,
            requires_full_scan: !invalidated_paths.is_empty()
                || header
                    .as_ref()
                    .is_none_or(|header| header.producer_generation == 0),
            generation: header.map(|header| header.generation),
            invalidated_records,
            invalidated_paths,
            recovery_observation,
        })
    }

    /// Identity of the last scan that left nothing to publish; see `remember_settled_scan`.
    pub(crate) fn settled_scan(&self, control: &InvocationControl) -> Result<Option<String>> {
        self.journal.rows.get(SETTLED_SCAN_KEY, control)
    }

    /// Every part of the first import is stored, so the project may be uploaded.
    pub(crate) fn finish_first_import(&self, control: &InvocationControl) -> Result<()> {
        self.journal.rows.set_unfinished(false, control)
    }

    /// Lets a later app start skip reading this checkout while `scan` stays the same.
    /// Example: derive `scan` from `before_scan(control)?.token` and the file listing.
    pub(crate) fn remember_settled_scan(
        &self,
        scan: &str,
        control: &InvocationControl,
    ) -> Result<()> {
        let row = self.journal.rows.put(SETTLED_SCAN_KEY, &scan)?;
        self.journal.rows.apply(vec![row], control)
    }

    /// What this checkout's scans learned about binary files; see `remember_binary_files`.
    pub(crate) fn binary_files(&self, control: &InvocationControl) -> Result<Option<BinaryFiles>> {
        self.journal.rows.get(BINARY_FILES_KEY, control)
    }

    /// Lets a scan after the next app start skip binary files that did not change.
    pub(crate) fn remember_binary_files(
        &self,
        files: &BinaryFiles,
        control: &InvocationControl,
    ) -> Result<()> {
        let row = self.journal.rows.put(BINARY_FILES_KEY, files)?;
        self.journal.rows.apply(vec![row], control)
    }

    /// Returns original pending producer input before any new filesystem scan.
    /// Example: replay this batch through Semantic with the same operation ID after restart.
    pub(crate) fn pending(
        &self,
        control: &InvocationControl,
    ) -> Result<Option<FrozenIndexPublication>> {
        self.replayable(false, control)
    }

    /// Like `pending`, for the producer that divides its first acceptance.
    pub(crate) fn pending_import(
        &self,
        control: &InvocationControl,
    ) -> Result<Option<FrozenIndexPublication>> {
        self.replayable(true, control)
    }

    fn replayable(
        &self,
        sends_the_rest: bool,
        control: &InvocationControl,
    ) -> Result<Option<FrozenIndexPublication>> {
        self.journal.rows.ensure(control)?;
        let Some(header) = self
            .journal
            .rows
            .get::<CheckpointHeader>("header", control)?
        else {
            return Ok(None);
        };
        if header
            .pending
            .as_ref()
            .is_some_and(|pending| !pending.ready)
        {
            self.journal.discard_unpublished_draft(control)?;
            return Ok(None);
        }
        let Some(publication) = self.journal.pending(control)? else {
            return Ok(None);
        };
        let mut unavailable =
            self.unavailable_headers(&self.journal.binding.selection_id, control)?;
        unavailable
            .extend(self.unavailable_headers(&self.journal.rows.producer_selection_id(), control)?);
        if self
            .journal
            .supersede_recovered_pending(&publication, &unavailable, control)?
        {
            return Ok(None);
        }
        if unavailable.is_empty()
            && self
                .journal
                .supersede_oversized_pending(&publication, sends_the_rest, control)?
        {
            return Ok(None);
        }
        Ok(Some(publication))
    }

    /// Filters unchanged stale files and freezes exact changed input for the Semantic boundary.
    /// For a producer that publishes once per scan, so a first acceptance is never split.
    /// Example: a full scan after restart publishes only changes against this checkout's old base.
    pub(crate) fn freeze_batch(
        &self,
        batch: IndexBatchRequest,
        full: bool,
        before: IndexSourceBase,
        control: &InvocationControl,
    ) -> Result<Option<FrozenIndexPublication>> {
        self.freeze(&batch, full, before, &[], false, control)
            .map(|frozen| frozen.map(|(publication, _)| publication))
    }

    /// Failed source paths retain their last accepted records and checkpoint. The flag tells that
    /// changes over the size limit were left for the next publication, which takes the same batch.
    /// Example: freeze healthy files with `failed_paths = &["broken.pdf".into()]`.
    pub(crate) fn freeze_batch_with_failures(
        &self,
        batch: &IndexBatchRequest,
        full: bool,
        before: IndexSourceBase,
        failed_paths: &[String],
        control: &InvocationControl,
    ) -> Result<Option<(FrozenIndexPublication, bool)>> {
        self.freeze(batch, full, before, failed_paths, true, control)
    }

    fn freeze(
        &self,
        batch: &IndexBatchRequest,
        full: bool,
        before: IndexSourceBase,
        failed_paths: &[String],
        sends_the_rest: bool,
        control: &InvocationControl,
    ) -> Result<Option<(FrozenIndexPublication, bool)>> {
        let recovery = before.recovery_observation.as_ref();
        if recovery.is_some()
            && (!full
                || failed_paths
                    .iter()
                    .any(|path| before.invalidated_paths.contains(path)))
        {
            return Err(invalid_checkpoint(
                format!("full={full}, failed={failed_paths:?}"),
                "a full source scan that parses every path with unavailable records before producer-pin recovery",
            ));
        }
        // A repair republishes the whole source like a first acceptance, so a file that fails
        // now (an image-only PDF) stays absent until it parses; its old revisions remain history.
        let failed_paths = if recovery.is_some() {
            &[][..]
        } else {
            failed_paths
        };
        let protected: BTreeSet<_> = failed_paths.iter().map(String::as_str).collect();
        let mut inventory = source_projection::projected_inventory(batch)?;
        let projected: BTreeSet<_> = inventory.iter().map(|entry| entry.path.clone()).collect();
        let successfully_projected_invalidations = before
            .invalidated_paths
            .intersection(&projected)
            .filter(|path| !protected.contains(path.as_str()))
            .cloned()
            .collect::<BTreeSet<_>>();
        let current = self
            .journal
            .rows
            .get::<CheckpointHeader>("header", control)?;
        let invalidated_records = self.unavailable_element_records(control)?;
        let current_recovery = if recovery.is_some() {
            Some(self.observe_recovery_scope(control)?)
        } else {
            None
        };
        if invalidated_records != before.invalidated_records
            || self.scan_token(
                current.as_ref(),
                &invalidated_records,
                current_recovery.as_ref(),
            )? != before.token
        {
            return Err(invalid_checkpoint(
                &before.token,
                "the unchanged checkout checkpoint and unavailable source records captured before parsing",
            ));
        }
        // Loaded only here: idle rounds never compare it. The rows of a large project take
        // seconds to decode, so a partial scan reads only those of the paths it names.
        // The token above and the generation check in `establish_base` bracket this read.
        let named = projected
            .iter()
            .chain(&batch.removed_paths)
            .map(String::as_str)
            .collect();
        let (paths, complete) = if before.generation.is_some() {
            self.journal
                .checkpoint_paths((!full).then_some(&named), control)?
        } else {
            (vec![], true)
        };
        let accepted: Vec<_> = paths.iter().map(|path| path.digest.clone()).collect();
        let retained: Vec<_> = accepted
            .iter()
            .filter(|previous| {
                protected.contains(previous.path.as_str()) && !projected.contains(&previous.path)
            })
            .cloned()
            .collect();
        inventory.extend(retained);
        inventory.sort_by(|left, right| left.path.cmp(&right.path));
        self.establish_base(&inventory, full, before.generation, control)?;
        let initial = self.journal.header(control)?.producer_generation == 0;
        if initial && !full {
            return Err(invalid_checkpoint(
                &self.journal.binding.checkout_id,
                "a complete first acceptance to protect the verified source base",
            ));
        }
        // A verified existing base is pinned by one complete acceptance: its unchanged paths would
        // never be sent again. Without a base, a producer that sends the rest may start with a part.
        let whole = (initial && !accepted.is_empty())
            || (full && accepted.is_empty() && !sends_the_rest)
            || !before.invalidated_paths.is_empty()
            || recovery.is_some();
        let mut changed = if initial || recovery.is_some() {
            inventory.iter().map(|entry| entry.path.clone()).collect()
        } else {
            changed_paths(&inventory, &accepted)
        };
        changed.extend(successfully_projected_invalidations);
        changed.retain(|path| !protected.contains(path.as_str()));
        let mut removed = removed_paths(batch, full, &inventory, &accepted);
        removed.retain(|path| !protected.contains(path.as_str()));
        let mut callers = source_projection::affected_callers(batch, &changed);
        let mut left_over = false;
        let mut known = None;
        if whole {
            changed.extend(callers);
        } else {
            let elements = self.accepted_elements(batch, &paths, complete, control)?;
            callers.extend(self.outdated_callers(batch, &paths, &elements, control)?);
            callers.retain(|path| !protected.contains(path.as_str()));
            let mut sent = self.sent.lock().unwrap_or_else(|error| error.into_inner());
            let selected = source_projection::bounded_changed_paths(
                batch,
                &changed,
                &callers,
                &accepted,
                &sent,
                removed.is_empty(),
            );
            let mut waiting = &changed | &callers;
            waiting.retain(|path| !selected.contains(path));
            left_over = !waiting.is_empty();
            if waiting.is_subset(&sent) {
                sent.clear(); // Every path had its turn.
            }
            if left_over {
                sent.extend(selected.iter().cloned());
            }
            if left_over && accepted.is_empty() {
                // Before the part is stored: a stop in between must not let it pass for the whole.
                self.journal.rows.set_unfinished(true, control)?;
            }
            changed = selected;
            known = Some(elements);
        }
        if changed.is_empty()
            && removed.is_empty()
            && self
                .journal
                .header(control)?
                .last_acknowledged_operation
                .is_some()
        {
            return Ok(None);
        }
        // A never-accepted failed path has nothing to preserve in the source partition.
        let protects_accepted = accepted
            .iter()
            .any(|entry| protected.contains(entry.path.as_str()));
        let replace_all = full && !protects_accepted && changed.len() == inventory.len();
        let mut batch = selected_batch(batch, &changed, &removed, known.as_ref());
        if replace_all {
            // A complete source replacement needs one provider scope, not thousands of path filters.
            batch.replace_paths.clear();
            batch.removed_paths.clear();
        }
        self.rewrite_references(&mut batch, control)?;
        let partition = source_partition(&batch);
        batch.revision_observation = Some(match recovery {
            Some(observed) => observed.publication_observation(&self.journal.binding),
            None => self.journal.observation(&partition, control)?,
        });
        let frozen = FrozenIndexPublication {
            operation_id: format!("source-index-{}", uuid::Uuid::new_v4()),
            batch,
            inventory: inventory
                .into_iter()
                .filter(|entry| changed.contains(&entry.path))
                .collect(),
        };
        if let Some(observed) = recovery {
            let mut headers =
                self.unavailable_headers(&self.journal.binding.selection_id, control)?;
            headers.extend(
                self.unavailable_headers(&self.journal.rows.producer_selection_id(), control)?,
            );
            headers.retain(|header| self.unavailable_source_scope(header).is_some());
            let recovery =
                self.journal
                    .prepare_recovered_publication(&frozen, observed.clone(), headers)?;
            self.journal
                .freeze_with_recovery(&frozen, Some(&recovery), control)?;
        } else {
            self.journal.freeze(&frozen, control)?;
        }
        Ok(Some((frozen, left_over)))
    }

    /// Advances only the scope that Semantic actually accepted.
    /// Example: call after the final ingestion page, including its source-descriptor write, succeeds.
    pub(crate) fn acknowledge(
        &self,
        receipt: &SemanticRevisionPublicationReceipt,
        control: &InvocationControl,
    ) -> Result<()> {
        self.journal.acknowledge(receipt, control)
    }

    fn scan_token(
        &self,
        header: Option<&CheckpointHeader>,
        invalidated_records: &BTreeMap<SemanticRecordRef, String>,
        recovery: Option<&super::recovery_observation::RecoveredSourceObservation>,
    ) -> Result<String> {
        let invalidated = invalidated_records.iter().collect::<Vec<_>>();
        let recovered_scope = recovery.map(|observed| {
            (
                &observed.working.selection.selection_id,
                &observed.working.selection.source_context,
                &observed.working.expected.records,
                &observed.working.expected.connection_ids,
                &observed.working.expected.artifact_edits,
                &observed.producer,
            )
        });
        let bytes =
            serde_json::to_vec(&(&self.journal.binding, header, invalidated, recovered_scope))
                .map_err(lumvise_db_core::DbError::from)?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }

    fn observe_recovery_scope(
        &self,
        control: &InvocationControl,
    ) -> Result<super::recovery_observation::RecoveredSourceObservation> {
        self.journal
            .observe_recovered_scope(&self.recovery_partition(), control)
    }

    fn checkpoint_recovery_observation(
        &self,
        header: Option<&CheckpointHeader>,
        invalidated: &BTreeMap<SemanticRecordRef, String>,
        control: &InvocationControl,
    ) -> Result<Option<super::recovery_observation::RecoveredSourceObservation>> {
        if header.is_none() || invalidated.is_empty() {
            return Ok(None);
        }
        let observed = self.observe_recovery_scope(control)?;
        let previous = self
            .journal
            .observation(&self.recovery_partition(), control)?;
        if observed.matches_frozen(&previous) {
            return Ok(None);
        }
        Ok(Some(observed))
    }

    fn recovery_partition(&self) -> SemanticPartition {
        SemanticPartition {
            project_root: self.journal.project_root.clone(),
            provider_instance_id: Some(self.journal.binding.provider_instance_id.clone()),
            replace_paths: vec![],
        }
    }

    fn unavailable_element_records(
        &self,
        control: &InvocationControl,
    ) -> Result<BTreeMap<SemanticRecordRef, String>> {
        let selections = BTreeSet::from([
            self.journal.rows.producer_selection_id(),
            self.journal.binding.selection_id.clone(),
        ]);
        let mut records = BTreeMap::new();
        for selection_id in selections {
            let headers = self.unavailable_headers(&selection_id, control)?;
            for header in headers {
                self.retain_unavailable_source_record(&mut records, &header)?;
            }
        }
        Ok(records)
    }

    fn unavailable_headers(
        &self,
        selection_id: &str,
        control: &InvocationControl,
    ) -> Result<Vec<SemanticRevisionRecordHeader>> {
        let result = self.journal.semantic(
            SemanticOperation::UnavailableRevisions {
                project_root: self.journal.project_root.clone(),
                selection_id: selection_id.into(),
            },
            control,
        )?;
        let SemanticResult::UnavailableRevisions(headers) = result else {
            return Err(invalid_checkpoint(
                selection_id,
                "selected unavailable revision headers",
            ));
        };
        Ok(headers)
    }

    fn retain_unavailable_source_record(
        &self,
        records: &mut BTreeMap<SemanticRecordRef, String>,
        header: &SemanticRevisionRecordHeader,
    ) -> Result<()> {
        let Some((record, path)) = self.unavailable_source_scope(header) else {
            return Ok(());
        };
        if records
            .get(&record)
            .is_some_and(|previous| previous != &path)
        {
            return Err(invalid_checkpoint(
                &record.record_id,
                "one stable source path for an unavailable selected revision",
            ));
        }
        records.insert(record, path);
        Ok(())
    }

    fn unavailable_source_scope(
        &self,
        header: &SemanticRevisionRecordHeader,
    ) -> Option<(SemanticRecordRef, String)> {
        if header.unavailable.is_none() || header.record.kind != SemanticRecordKind::Element {
            return None;
        }
        let scope = header.element_scope.as_ref()?;
        if scope.provider_instance_id.as_deref()
            != Some(self.journal.binding.provider_instance_id.as_str())
        {
            return None;
        }
        Some((header.record.clone(), scope.path.clone()))
    }

    fn establish_base(
        &self,
        inventory: &[IndexPathDigest],
        full: bool,
        generation: Option<i64>,
        control: &InvocationControl,
    ) -> Result<()> {
        if generation.is_none() && !full {
            return Err(invalid_checkpoint(
                &self.journal.binding.checkout_id,
                "a complete first scan for source verification",
            ));
        }
        self.journal.attach(inventory, control)?;
        if let Some(generation) = generation {
            if self.journal.header(control)?.generation != generation {
                return Err(invalid_checkpoint(
                    &self.journal.binding.checkout_id,
                    "the checkout base observed before parsing",
                ));
            }
        }
        Ok(())
    }

    fn rewrite_references(
        &self,
        batch: &mut IndexBatchRequest,
        control: &InvocationControl,
    ) -> Result<()> {
        let incoming = batch
            .semantic_elements
            .iter()
            .map(|element| element.semantic_element_id.clone())
            .collect::<BTreeSet<_>>();
        let mut remaps = BTreeMap::<String, String>::new();
        for parent in batch
            .semantic_elements
            .iter_mut()
            .filter_map(|element| element.parent_element_id.as_mut())
        {
            self.rewrite_reference(parent, &incoming, &mut remaps, control)?;
        }
        for edge in &mut batch.semantic_relationships {
            self.rewrite_reference(&mut edge.source_element_id, &incoming, &mut remaps, control)?;
            let Some(target) = edge.target_element_id.as_mut() else {
                continue;
            };
            let original = target.clone();
            self.rewrite_reference(target, &incoming, &mut remaps, control)?;
            for locator in [&mut edge.target_label, &mut edge.target_locator]
                .into_iter()
                .flatten()
            {
                if *locator == original {
                    *locator = target.clone();
                }
            }
        }
        Ok(())
    }

    /// The accepted ID of each element in `paths` and of each connection target by its scanner ID.
    /// `complete` tells that `paths` holds every row, so an unknown target is a new element.
    fn accepted_elements(
        &self,
        batch: &IndexBatchRequest,
        paths: &[CheckpointPath],
        complete: bool,
        control: &InvocationControl,
    ) -> Result<BTreeMap<String, String>> {
        let mut accepted: BTreeMap<String, String> = paths
            .iter()
            .flat_map(|path| path.elements.clone())
            .collect();
        if !complete {
            for target in batch
                .semantic_relationships
                .iter()
                .filter_map(|edge| edge.target_element_id.as_ref())
                .collect::<BTreeSet<_>>()
            {
                if !accepted.contains_key(target) {
                    if let Some(id) = self.journal.accepted_element(target, control)? {
                        accepted.insert(target.clone(), id);
                    }
                }
            }
        }
        Ok(accepted)
    }

    fn outdated_callers(
        &self,
        batch: &IndexBatchRequest,
        paths: &[CheckpointPath],
        accepted: &BTreeMap<String, String>,
        control: &InvocationControl,
    ) -> Result<BTreeSet<String>> {
        // A connection is stored with the path of its source, so other paths hold none of these.
        let sources: BTreeSet<_> = batch
            .semantic_elements
            .iter()
            .map(|element| &element.path)
            .collect();
        let connections = paths
            .iter()
            .filter(|path| sources.contains(&path.digest.path))
            .flat_map(|path| path.connections.keys().cloned())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        // Before the first acceptance the project does not exist, so it cannot be asked.
        let connections = if connections.is_empty() {
            vec![]
        } else {
            self.journal
                .acknowledged_connections(&connections, control)?
        };
        Ok(source_projection::outdated_callers(
            batch,
            accepted,
            &connections,
        ))
    }

    fn rewrite_reference(
        &self,
        reference: &mut String,
        incoming: &BTreeSet<String>,
        remaps: &mut BTreeMap<String, String>,
        control: &InvocationControl,
    ) -> Result<()> {
        if incoming.contains(reference) {
            return Ok(());
        }
        let accepted = match remaps.get(reference) {
            Some(id) => Some(id.clone()),
            None => self.journal.accepted_element(reference, control)?,
        };
        if let Some(accepted) = accepted {
            remaps.insert(reference.clone(), accepted.clone());
            *reference = accepted;
        }
        Ok(())
    }
}

fn changed_paths(inventory: &[IndexPathDigest], previous: &[IndexPathDigest]) -> BTreeSet<String> {
    let previous = previous
        .iter()
        .map(|entry| (&entry.path, entry))
        .collect::<BTreeMap<_, _>>();
    inventory
        .iter()
        .filter(|entry| previous.get(&entry.path).is_none_or(|old| *old != *entry))
        .map(|entry| entry.path.clone())
        .collect()
}

fn removed_paths(
    batch: &IndexBatchRequest,
    full: bool,
    inventory: &[IndexPathDigest],
    previous: &[IndexPathDigest],
) -> BTreeSet<String> {
    let current = inventory
        .iter()
        .map(|entry| &entry.path)
        .collect::<BTreeSet<_>>();
    let reported = batch.removed_paths.iter().collect::<BTreeSet<_>>();
    // The scanner reports a removal until its scan settles; publishing it once is enough.
    previous
        .iter()
        .filter(|entry| reported.contains(&entry.path) || (full && !current.contains(&entry.path)))
        .map(|entry| entry.path.clone())
        .collect()
}

/// Copies the paths of one publication. With `known`, connections to elements that only a later
/// publication stores stay out; `outdated_callers` then sends their files again.
fn selected_batch(
    batch: &IndexBatchRequest,
    changed: &BTreeSet<String>,
    removed: &BTreeSet<String>,
    known: Option<&BTreeMap<String, String>>,
) -> IndexBatchRequest {
    let (now, later): (Vec<_>, Vec<_>) = batch
        .semantic_elements
        .iter()
        .partition(|element| changed.contains(&element.path));
    let ids = now
        .iter()
        .map(|element| element.semantic_element_id.as_str())
        .collect::<BTreeSet<_>>();
    let later = known.map_or_else(BTreeSet::new, |known| {
        later
            .iter()
            .map(|element| element.semantic_element_id.as_str())
            .filter(|id| !known.contains_key(*id))
            .collect()
    });
    let semantic_relationships = batch
        .semantic_relationships
        .iter()
        .filter(|edge| {
            ids.contains(edge.source_element_id.as_str())
                && edge
                    .target_element_id
                    .as_deref()
                    .is_none_or(|target| !later.contains(target))
        })
        .cloned()
        .collect();
    IndexBatchRequest {
        provider_instance_id: batch.provider_instance_id.clone(),
        project_root: batch.project_root.clone(),
        revision_observation: batch.revision_observation.clone(),
        replace_paths: changed.iter().cloned().collect(),
        removed_paths: removed.iter().cloned().collect(),
        semantic_sources: batch.semantic_sources.clone(),
        semantic_elements: now.into_iter().cloned().collect(),
        semantic_relationships,
    }
}

fn source_partition(batch: &IndexBatchRequest) -> SemanticPartition {
    SemanticPartition {
        project_root: batch.project_root.clone(),
        provider_instance_id: Some(batch.provider_instance_id.clone()),
        replace_paths: batch
            .replace_paths
            .iter()
            .chain(&batch.removed_paths)
            .cloned()
            .collect(),
    }
}
