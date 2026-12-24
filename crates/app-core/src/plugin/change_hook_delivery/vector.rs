//! Owns vector change-hook computation; persistence and acknowledgement use the existing owner.
use super::*;
use crate::workspace_activity::EmbeddingBatch;
use lumvise_db_core::{
    ArtifactTextVector, ArtifactTextVectorizer, ChangeBatch, SemanticArtifact, SemanticElement,
    TextEmbeddingTask,
};
use lumvise_project_indexer::{
    FilesystemProjectSource, ProjectSource, ScanError, element_search_text, html_section_texts,
};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use tracing::warn;

/// The first retry of a skipped element comes in the next cycle, then the wait doubles.
const FIRST_RETRY_SECONDS: i64 = 10;
const MAX_RETRY_SECONDS: i64 = 3_600;
const PROGRESS_GROUP_SIZE: usize = 16;
/// The indexer extracts nothing from larger files either.
const MAX_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

/// Elements acknowledged without a vector because their file could not be read as indexed, by hook.
/// The file may return to its indexed content, which is no change and is not delivered again.
/// shortcut: a restart forgets them; find active elements without a vector if that matters.
#[derive(Default)]
pub(in crate::plugin) struct SkippedVectors(Mutex<HashMap<String, HashMap<String, Retry>>>);

struct Retry {
    due: i64,
    wait: i64,
}

impl SkippedVectors {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, HashMap<String, Retry>>> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }

    pub(super) fn keep_only(&self, registrations: &[ChangeHookRegistration]) {
        self.lock().retain(|hook, _| {
            registrations
                .iter()
                .any(|registration| &registration.hook_name == hook)
        });
    }

    fn add(&self, hook: &str, ids: Vec<String>, now: i64) {
        if ids.is_empty() {
            return;
        }
        let retries = ids.into_iter().map(|id| {
            let wait = FIRST_RETRY_SECONDS;
            (id, Retry { due: now, wait })
        });
        self.lock().entry(hook.into()).or_default().extend(retries);
    }

    /// One batch of elements to try again, longest due first.
    fn due(&self, hook: &str, now: i64) -> HashSet<String> {
        let skipped = self.lock();
        let mut due = skipped
            .get(hook)
            .into_iter()
            .flatten()
            .filter(|(_, retry)| retry.due <= now)
            .collect::<Vec<_>>();
        due.sort_by_key(|(id, retry)| (retry.due, *id));
        due.truncate(HOOK_BATCH_SIZE);
        due.into_iter().map(|(id, _)| id.clone()).collect()
    }

    /// Forgets the tried elements except those skipped again.
    fn tried(&self, hook: &str, tried: &HashSet<String>, skipped: &HashSet<String>, now: i64) {
        if let Some(retries) = self.lock().get_mut(hook) {
            retries.retain(|id, retry| {
                if skipped.contains(id) {
                    retry.due = now + retry.wait;
                    retry.wait = (retry.wait * 2).min(MAX_RETRY_SECONDS);
                }
                skipped.contains(id) || !tried.contains(id)
            });
        }
    }
}

struct VectorWork {
    elements: Vec<ElementText>,
    artifacts: Vec<SemanticArtifact>,
}

#[derive(Clone)]
struct ElementText {
    semantic_element_id: String,
    /// The content version `text` was read for; `None` when `text` is only the name.
    content_fingerprint: Option<String>,
    text: String,
}

impl PluginEndpoints<'_> {
    pub(super) fn run_vector_hook(
        &self,
        registration: &ChangeHookRegistration,
        vectorizer: &(dyn ArtifactTextVectorizer + Send + Sync),
        now_unix_seconds: i64,
    ) -> Result<ChangeHookRun> {
        let batch = self.vector_dirty_batch(&registration.hook_name)?;
        let (work, skipped) = self.vector_work(registration, &batch)?;
        let mut run = vector_run(&registration.hook_name, &batch);
        let progress =
            self.compute_and_store_vectors(&registration.scope.project_root, work, vectorizer)?;
        run.delivered = batch.changed.len();
        self.app.plugin_host_services.skipped_vectors.add(
            &registration.hook_name,
            skipped,
            now_unix_seconds,
        );
        run.acknowledged = self.acknowledge_change_hook(batch)?;
        if run.acknowledged {
            if let Some(progress) = &progress {
                progress.succeeded();
            }
        }
        Ok(run)
    }

    /// Embeds elements whose file can be read as indexed again.
    pub(super) fn retry_skipped_vectors(
        &self,
        registration: &ChangeHookRegistration,
        vectorizer: &(dyn ArtifactTextVectorizer + Send + Sync),
        now_unix_seconds: i64,
    ) -> Result<()> {
        let hook = &registration.hook_name;
        let root = &registration.scope.project_root;
        let retries = &self.app.plugin_host_services.skipped_vectors;
        let due = retries.due(hook, now_unix_seconds);
        if due.is_empty() {
            return Ok(());
        }
        let mut elements = self.vector_elements(root, due.clone())?;
        elements.retain(|element| element.lifecycle == "active");
        let (elements, skipped) = self.content_texts(root, elements)?;
        let work = VectorWork {
            elements,
            artifacts: Vec::new(),
        };
        if let Some(progress) = self.compute_and_store_vectors(root, work, vectorizer)? {
            progress.succeeded();
        }
        let skipped = skipped.into_iter().collect();
        retries.tried(hook, &due, &skipped, now_unix_seconds);
        Ok(())
    }

    fn vector_dirty_batch(&self, hook_name: &str) -> Result<ChangeBatch> {
        match self.app.semantic.execute(
            SemanticOperation::ChangeHookDirtyBatch {
                hook_name: hook_name.into(),
                maximum_elements: HOOK_BATCH_SIZE,
            },
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::ChangeHookBatch(batch) => Ok(batch),
            other => Err(semantic_result_error(
                "vector change hook dirty batch",
                other,
            )),
        }
    }

    /// Returns the texts to embed and the skipped elements of `content_texts`.
    fn vector_work(
        &self,
        registration: &ChangeHookRegistration,
        batch: &ChangeBatch,
    ) -> Result<(VectorWork, Vec<String>)> {
        if batch.changed.is_empty() {
            let work = VectorWork {
                elements: Vec::new(),
                artifacts: Vec::new(),
            };
            return Ok((work, Vec::new()));
        }
        let ids = batch
            .changed
            .iter()
            .map(|change| change.element_id.clone())
            .collect::<HashSet<_>>();
        let elements = self.vector_elements(&registration.scope.project_root, ids.clone())?;
        let artifacts = active_artifacts(&elements, self.vector_artifacts(ids)?);
        let elements = elements
            .into_iter()
            .filter(|element| element.lifecycle == "active" && !element.name.trim().is_empty())
            .collect();
        let root = registration.scope.project_root.as_str();
        let (elements, skipped) = if Path::new(root).is_absolute() {
            self.content_texts(root, elements)?
        } else {
            (elements.into_iter().map(name_text).collect(), Vec::new())
        };
        let work = VectorWork {
            elements,
            artifacts,
        };
        Ok((work, skipped))
    }

    /// Returns the texts to embed and the elements whose file could not be read as indexed.
    fn content_texts(
        &self,
        root: &str,
        elements: Vec<SemanticElement>,
    ) -> Result<(Vec<ElementText>, Vec<String>)> {
        let embedded = self.embedded_elements(root, &elements)?;
        let project = FilesystemProjectSource::open(root);
        let mut files = BTreeMap::<String, Vec<SemanticElement>>::new();
        for element in elements {
            if embedded.contains(&element.semantic_element_id) {
                continue;
            }
            let extraction = &element.metadata["indexer_metadata"]["extraction"];
            if element.content_fingerprint.is_some() && extraction["status"] != "binary" {
                files.entry(element.path.clone()).or_default().push(element);
            }
        }
        let mut texts = Vec::new();
        let mut skipped = Vec::new();
        for (path, elements) in files {
            let file = self.file_metadata(root, &elements)?;
            let source = match file["markdown_alias"]["content"].as_str() {
                // Text of a converted document; converting again is slow.
                Some(markdown) => Ok(Some(markdown.into())),
                None => project
                    .as_ref()
                    .map_err(ToString::to_string)
                    .and_then(|project| indexed_source(project, &path, &file)),
            };
            match source {
                Ok(Some(source)) => texts.extend(file_texts(&source, elements)),
                Ok(None) => {}
                Err(reason) => {
                    warn!(
                        target: "app-core::plugin_background_driver",
                        project_root = root,
                        path = path,
                        reason = reason,
                        elements = elements.len(),
                        "content vectors wait for the file"
                    );
                    skipped.extend(
                        elements
                            .into_iter()
                            .map(|element| element.semantic_element_id),
                    );
                }
            }
        }
        Ok((texts, skipped))
    }

    /// Elements embedded before a restart or failure interrupted their batch.
    fn embedded_elements(
        &self,
        root: &str,
        elements: &[SemanticElement],
    ) -> Result<HashSet<String>> {
        let Some(engine) = self.plugin_vector_engine()? else {
            return Ok(HashSet::new());
        };
        match self.app.semantic.execute(
            SemanticOperation::ElementsWithCurrentTextVectors {
                project_root: root.into(),
                semantic_element_ids: elements
                    .iter()
                    .map(|element| element.semantic_element_id.clone())
                    .collect(),
                engine_id: engine.engine_id,
                model: engine.model,
            },
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::ElementsWithCurrentTextVectors(ids) => Ok(ids),
            other => Err(semantic_result_error("embedded elements", other)),
        }
    }

    /// What the indexer stored on the file element that contains `elements`.
    fn file_metadata(&self, root: &str, elements: &[SemanticElement]) -> Result<Value> {
        let mut element = elements
            .iter()
            .find(|element| element.element_kind == "file")
            .or(elements.first())
            .cloned();
        // The bound only guards against a parent cycle.
        for _ in 0..256 {
            let Some(current) = element else { break };
            if current.element_kind == "file" {
                return Ok(current.metadata["indexer_metadata"].clone());
            }
            let parent = current
                .parent_element_id
                .into_iter()
                .collect::<HashSet<_>>();
            element = if parent.is_empty() {
                None
            } else {
                self.vector_elements(root, parent)?.pop()
            };
        }
        Ok(Value::Null)
    }

    fn vector_elements(&self, root: &str, ids: HashSet<String>) -> Result<Vec<SemanticElement>> {
        match self.app.semantic.execute(
            SemanticOperation::ElementsByIds {
                project_root: root.into(),
                semantic_element_ids: ids,
            },
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::Elements(elements) => Ok(elements),
            other => Err(semantic_result_error("vector elements", other)),
        }
    }

    fn vector_artifacts(&self, ids: HashSet<String>) -> Result<Vec<SemanticArtifact>> {
        match self.app.semantic.execute(
            SemanticOperation::ArtifactsForElements {
                semantic_element_ids: ids,
            },
            &InvocationControl::sixty_seconds(),
        )? {
            SemanticResult::Artifacts(artifacts) => Ok(artifacts),
            other => Err(semantic_result_error("vector artifacts", other)),
        }
    }

    fn compute_and_store_vectors(
        &self,
        root: &str,
        work: VectorWork,
        vectorizer: &dyn ArtifactTextVectorizer,
    ) -> Result<Option<EmbeddingBatch>> {
        let total = work.texts().len();
        if total == 0 {
            return Ok(None);
        }
        let mut progress = self
            .app
            .plugin_host_services
            .activity()
            .track_embeddings(root, total);
        // One revision group can hold every element of a fresh index, so the
        // dirty batch is not bounded; store each chunk as soon as it is embedded.
        let chunks = work.into_chunks();
        let last = chunks.len() - 1;
        for (index, chunk) in chunks.into_iter().enumerate() {
            let vectors = embed_work(vectorizer, &chunk.texts(), &mut progress)?;
            if index == last {
                progress.saving();
            }
            let VectorWork {
                elements,
                artifacts,
            } = chunk;
            let mut vectors = vectors.into_iter();
            let element_vectors = vectors.by_ref().take(elements.len()).collect::<Vec<_>>();
            let elements = elements.into_iter().zip(element_vectors);
            if Path::new(root).is_absolute() {
                self.store_content_work(
                    root,
                    elements
                        .filter_map(|item| stored_content(root, item))
                        .collect(),
                )?;
            } else {
                self.store_name_work(root, elements.map(|item| stored_name(root, item)).collect())?;
            }
            let artifacts = artifacts.into_iter().zip(vectors);
            self.store_artifact_work(root, artifacts.map(stored_artifact).collect())?;
        }
        Ok(Some(progress))
    }

    fn store_name_work(
        &self,
        root: &str,
        vectors: Vec<StoredSemanticElementNameVector>,
    ) -> Result<()> {
        if vectors.is_empty() {
            return Ok(());
        }
        self.app.semantic.execute(
            SemanticOperation::StoreElementNameVectors {
                project_root: root.into(),
                vectors,
            },
            &InvocationControl::sixty_seconds(),
        )?;
        Ok(())
    }

    fn store_content_work(
        &self,
        root: &str,
        mut vectors: Vec<StoredSemanticElementTextVector>,
    ) -> Result<()> {
        if vectors.is_empty() {
            return Ok(());
        }
        // Elements changed while embedding arrive again with their new content; storing them
        // now would fail the whole batch and embed the project from the start again.
        let ids = vectors
            .iter()
            .map(|vector| vector.semantic_element_id.clone())
            .collect();
        let current = self
            .vector_elements(root, ids)?
            .into_iter()
            .filter(|element| element.lifecycle == "active")
            .map(|element| (element.semantic_element_id, element.content_fingerprint))
            .collect::<HashMap<_, _>>();
        vectors.retain(|vector| {
            current.get(&vector.semantic_element_id)
                == Some(&Some(vector.content_fingerprint.clone()))
        });
        if !vectors.is_empty() {
            self.app.semantic.execute(
                SemanticOperation::StoreElementTextVectors {
                    project_root: root.into(),
                    vectors,
                },
                &InvocationControl::sixty_seconds(),
            )?;
        }
        Ok(())
    }

    fn store_artifact_work(
        &self,
        root: &str,
        mut vectors: Vec<StoredArtifactTextVector>,
    ) -> Result<()> {
        if vectors.is_empty() {
            return Ok(());
        }
        // As for elements: notes edited or deleted while embedding arrive again by themselves.
        let owners = vectors
            .iter()
            .map(|vector| vector.semantic_element_id.clone())
            .collect();
        let current = self.vector_artifacts(owners)?;
        let current = current
            .iter()
            .map(|artifact| (artifact.artifact_id.as_str(), artifact))
            .collect::<HashMap<_, _>>();
        vectors.retain(|vector| {
            current
                .get(vector.artifact_id.as_str())
                .is_some_and(|artifact| {
                    artifact.semantic_element_id == vector.semantic_element_id
                        && artifact_text(artifact) == Some(vector.source_text.as_str())
                })
        });
        if vectors.is_empty() {
            return Ok(());
        }
        self.app.semantic.execute(
            SemanticOperation::StoreArtifactTextVectors {
                project_root: root.into(),
                vectors,
            },
            &InvocationControl::sixty_seconds(),
        )?;
        Ok(())
    }
}

fn vector_run(name: &str, batch: &ChangeBatch) -> ChangeHookRun {
    ChangeHookRun {
        hook_name: name.into(),
        base_revision: batch.base_revision,
        target_revision: batch.target_revision,
        delivered: 0,
        retrying: 0,
        dead_lettered: 0,
        acknowledged: false,
    }
}

impl VectorWork {
    fn texts(&self) -> Vec<&str> {
        self.elements
            .iter()
            .map(|element| element.text.as_str())
            .chain(self.artifacts.iter().filter_map(artifact_text))
            .collect()
    }

    /// Splits into chunks of at most `HOOK_BATCH_SIZE` elements, each with the
    /// artifacts it owns; artifacts of owners without a text of their own follow.
    fn into_chunks(mut self) -> Vec<Self> {
        self.elements
            .sort_by(|left, right| left.semantic_element_id.cmp(&right.semantic_element_id));
        let mut owned = BTreeMap::<String, Vec<SemanticArtifact>>::new();
        for artifact in self.artifacts {
            owned
                .entry(artifact.semantic_element_id.clone())
                .or_default()
                .push(artifact);
        }
        let mut chunks = self
            .elements
            .chunks(HOOK_BATCH_SIZE)
            .map(|elements| Self {
                artifacts: elements
                    .iter()
                    .filter_map(|element| owned.remove(&element.semantic_element_id))
                    .flatten()
                    .collect(),
                elements: elements.to_vec(),
            })
            .collect::<Vec<_>>();
        let rest = owned.into_values().flatten().collect::<Vec<_>>();
        chunks.extend(rest.chunks(HOOK_BATCH_SIZE).map(|artifacts| Self {
            elements: Vec::new(),
            artifacts: artifacts.to_vec(),
        }));
        chunks
    }
}

fn name_text(element: SemanticElement) -> ElementText {
    ElementText {
        text: element.name.trim().into(),
        semantic_element_id: element.semantic_element_id,
        content_fingerprint: None,
    }
}

/// The file's indexed text, `None` if that version has none, or why it cannot be read now.
fn indexed_source(
    project: &FilesystemProjectSource,
    path: &str,
    file: &Value,
) -> std::result::Result<Option<String>, String> {
    let bytes = read_source(project, path).map_err(|error| error.reason)?;
    if bytes.len() as u64 > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    if !is_indexed_version(&bytes, file) {
        return Err("differs from the indexed version".into());
    }
    // For example a PDF that could not be converted; reading it again would not help.
    Ok(String::from_utf8(bytes).ok())
}

/// Reads through the indexer's own project boundary, at most one byte over the limit.
fn read_source(
    project: &FilesystemProjectSource,
    path: &str,
) -> std::result::Result<Vec<u8>, ScanError> {
    let mut bytes = Vec::new();
    project.with_file_reader(path, &mut |reader| {
        reader
            .take(MAX_SOURCE_BYTES + 1)
            .read_to_end(&mut bytes)
            .map(drop)
            .map_err(|error| ScanError {
                path: path.into(),
                reason: error.to_string(),
            })
    })?;
    Ok(bytes)
}

/// Line numbers fit only the version that was indexed; a changed file is indexed again anyway.
fn is_indexed_version(source: &[u8], file: &Value) -> bool {
    file["source_digest_sha256"]
        .as_str()
        .is_none_or(|digest| digest == hex::encode(Sha256::digest(source)))
}

fn file_texts(source: &str, elements: Vec<SemanticElement>) -> Vec<ElementText> {
    let lines = source.lines().collect::<Vec<_>>();
    let sections = if elements
        .iter()
        .any(|item| item.element_kind == "html_section")
    {
        html_section_texts(source).unwrap_or_default()
    } else {
        Vec::new()
    };
    let sections = sections
        .iter()
        .map(|section| (section.content_fingerprint.as_str(), section.text.as_str()))
        .collect::<HashMap<_, _>>();
    elements
        .into_iter()
        .filter_map(|element| {
            let line = |line: Option<i64>| line.and_then(|line| usize::try_from(line).ok());
            let search_text = |lines: &[&str], start, end| {
                let (path, kind) = (&element.path, &element.element_kind);
                element_search_text(lines, path, kind, element.name.trim(), start, end)
            };
            let text = if element.element_kind == "html_section" {
                // Several sections can share one line, so the text is found by fingerprint.
                let section = sections.get(element.content_fingerprint.as_deref()?)?;
                search_text(&[section], 1, 1)?
            } else {
                search_text(&lines, line(element.start_line)?, line(element.end_line)?)?
            };
            Some(ElementText {
                semantic_element_id: element.semantic_element_id,
                content_fingerprint: element.content_fingerprint,
                text,
            })
        })
        .collect()
}

fn active_artifacts(
    elements: &[SemanticElement],
    artifacts: Vec<SemanticArtifact>,
) -> Vec<SemanticArtifact> {
    let active_ids: HashSet<&str> = elements
        .iter()
        .filter(|element| element.lifecycle == "active")
        .map(|element| element.semantic_element_id.as_str())
        .collect();
    // Removal batches retain artifacts on inactive owners. They remain knowledge,
    // but cannot produce searchable vectors until that owner becomes active again.
    artifacts
        .into_iter()
        .filter(|artifact| {
            active_ids.contains(artifact.semantic_element_id.as_str())
                && artifact_text(artifact).is_some()
        })
        .collect()
}

fn artifact_text(artifact: &SemanticArtifact) -> Option<&str> {
    artifact
        .searchable_text
        .as_deref()
        .or(artifact.content.as_deref())
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn stored_name(
    root: &str,
    (element, vector): (ElementText, ArtifactTextVector),
) -> StoredSemanticElementNameVector {
    StoredSemanticElementNameVector {
        source_text: element.text,
        semantic_element_id: element.semantic_element_id,
        project_root: root.into(),
        vector,
    }
}

fn stored_content(
    root: &str,
    (element, vector): (ElementText, ArtifactTextVector),
) -> Option<StoredSemanticElementTextVector> {
    Some(StoredSemanticElementTextVector {
        semantic_element_id: element.semantic_element_id,
        project_root: root.into(),
        content_fingerprint: element.content_fingerprint?,
        chunk: 0,
        vector,
    })
}

fn stored_artifact(
    (artifact, vector): (SemanticArtifact, ArtifactTextVector),
) -> StoredArtifactTextVector {
    StoredArtifactTextVector {
        source_text: artifact_text(&artifact)
            .expect("filtered artifact text")
            .into(),
        artifact_id: artifact.artifact_id,
        semantic_element_id: artifact.semantic_element_id,
        vector,
    }
}

fn embed_work(
    vectorizer: &dyn ArtifactTextVectorizer,
    texts: &[&str],
    progress: &mut EmbeddingBatch,
) -> Result<Vec<ArtifactTextVector>> {
    let mut vectors = Vec::with_capacity(texts.len());
    for group in texts.chunks(PROGRESS_GROUP_SIZE) {
        let output = embed_group(vectorizer, group)?;
        progress.advance(output.len());
        vectors.extend(output);
    }
    Ok(vectors)
}

fn embed_group(
    vectorizer: &dyn ArtifactTextVectorizer,
    group: &[&str],
) -> Result<Vec<ArtifactTextVector>> {
    let output = vectorizer.vectorize_artifact_texts(group, TextEmbeddingTask::Document)?;
    if output.len() != group.len() {
        return Err(lumvise_db_core::DbError::vectorizer(format!(
            "{} vectors; expected {} ordered vectors",
            output.len(),
            group.len()
        ))
        .into());
    }
    Ok(output)
}
