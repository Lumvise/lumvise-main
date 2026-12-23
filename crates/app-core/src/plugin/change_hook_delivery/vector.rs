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

const PROGRESS_GROUP_SIZE: usize = 16;
/// The indexer extracts nothing from larger files either.
const MAX_SOURCE_BYTES: u64 = 32 * 1024 * 1024;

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
    ) -> Result<ChangeHookRun> {
        let batch = self.vector_dirty_batch(&registration.hook_name)?;
        let work = self.vector_work(registration, &batch)?;
        let mut run = vector_run(&registration.hook_name, &batch);
        let progress =
            self.compute_and_store_vectors(&registration.scope.project_root, work, vectorizer)?;
        run.delivered = batch.changed.len();
        run.acknowledged = self.acknowledge_change_hook(batch)?;
        if run.acknowledged {
            if let Some(progress) = &progress {
                progress.succeeded();
            }
        }
        Ok(run)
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

    fn vector_work(
        &self,
        registration: &ChangeHookRegistration,
        batch: &ChangeBatch,
    ) -> Result<VectorWork> {
        if batch.changed.is_empty() {
            return Ok(VectorWork {
                elements: Vec::new(),
                artifacts: Vec::new(),
            });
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
        let elements = if Path::new(root).is_absolute() {
            self.content_texts(root, elements)?
        } else {
            elements.into_iter().map(name_text).collect()
        };
        Ok(VectorWork {
            elements,
            artifacts,
        })
    }

    fn content_texts(
        &self,
        root: &str,
        elements: Vec<SemanticElement>,
    ) -> Result<Vec<ElementText>> {
        let embedded = self.embedded_elements(root, &elements)?;
        let project = FilesystemProjectSource::open(root).ok();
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
        for (path, elements) in files {
            let file = self.file_metadata(root, &elements)?;
            let source = match file["markdown_alias"]["content"].as_str() {
                // Text of a converted document; converting again is slow.
                Some(markdown) => Some(markdown.into()),
                None => project
                    .as_ref()
                    .and_then(|project| read_source(project, &path).ok().flatten())
                    .filter(|source| is_indexed_version(source, &file)),
            };
            if let Some(source) = source {
                texts.extend(file_texts(&source, elements));
            }
        }
        Ok(texts)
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

/// Reads through the indexer's own project boundary; `None` for too large or non-text files.
fn read_source(
    project: &FilesystemProjectSource,
    path: &str,
) -> std::result::Result<Option<String>, ScanError> {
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
    if bytes.len() as u64 > MAX_SOURCE_BYTES {
        return Ok(None);
    }
    Ok(String::from_utf8(bytes).ok())
}

/// Line numbers fit only the version that was indexed; a changed file is indexed again anyway.
fn is_indexed_version(source: &str, file: &Value) -> bool {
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
