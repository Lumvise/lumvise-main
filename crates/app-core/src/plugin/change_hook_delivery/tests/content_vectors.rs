use super::*;
use std::sync::{Arc, Mutex};

/// Records every embedded text; `before_embedding` runs once, on the first real batch.
struct RecordingVectorizer {
    model: &'static str,
    texts: Arc<Mutex<Vec<String>>>,
    before_embedding: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ArtifactTextVectorizer for RecordingVectorizer {
    fn vectorize_artifact_text(
        &self,
        text: &str,
        task: lumvise_db_core::TextEmbeddingTask,
    ) -> lumvise_db_core::Result<ArtifactTextVector> {
        let mut vector = TestVectorizer.vectorize_artifact_text(text, task)?;
        vector.model = Some(self.model.into());
        Ok(vector)
    }

    fn vectorize_artifact_texts(
        &self,
        texts: &[&str],
        task: lumvise_db_core::TextEmbeddingTask,
    ) -> lumvise_db_core::Result<Vec<ArtifactTextVector>> {
        if let Some(action) = self.before_embedding.lock().unwrap().take() {
            action();
        }
        let mut recorded = self.texts.lock().unwrap();
        recorded.extend(texts.iter().map(|text| text.to_string()));
        texts
            .iter()
            .map(|text| self.vectorize_artifact_text(text, task))
            .collect()
    }
}

struct Project {
    app: crate::AppCore,
    folder: tempfile::TempDir,
    texts: Arc<Mutex<Vec<String>>>,
}

impl Project {
    fn new() -> Self {
        let project = Self {
            app: crate::AppCore::in_memory().unwrap(),
            folder: tempfile::tempdir().unwrap(),
            texts: Arc::default(),
        };
        project.use_model("model-a", None);
        project
    }

    fn use_model(&self, model: &'static str, before: Option<Box<dyn FnOnce() + Send>>) {
        self.app
            .plugin_endpoints()
            .set_plugin_vectorizer(Box::new(RecordingVectorizer {
                model,
                texts: self.texts.clone(),
                before_embedding: Mutex::new(before),
            }))
            .unwrap();
    }

    fn root(&self) -> &str {
        self.folder.path().to_str().unwrap()
    }

    fn element(&self, id: &str, kind: &str, path: &str, lines: (i64, i64)) -> SemanticElement {
        SemanticElement {
            path: path.into(),
            element_kind: kind.into(),
            content_fingerprint: Some(fingerprint(id)),
            start_line: Some(lines.0),
            end_line: Some(lines.1),
            ..element_in(self.root(), id, id)
        }
    }

    fn sync(&self, elements: Vec<SemanticElement>) {
        execute(
            &self.app,
            SemanticOperation::SyncStructure {
                project_root: self.root().into(),
                elements,
                relationships: vec![],
            },
        );
    }

    /// Runs one cycle and returns the texts it embedded, sorted.
    fn cycle(&self) -> Vec<String> {
        self.cycle_at(1)
    }

    fn cycle_at(&self, now_unix_seconds: i64) -> Vec<String> {
        let report = self
            .app
            .plugin_endpoints()
            .run_change_hook_cycle(now_unix_seconds)
            .unwrap();
        assert!(vector_run_for(&report).acknowledged);
        let mut texts = std::mem::take(&mut *self.texts.lock().unwrap());
        texts.sort();
        texts
    }

    fn content_vector_ids(&self, model: &str) -> BTreeSet<String> {
        let SemanticResult::ElementVectorSearch(found) = execute(
            &self.app,
            SemanticOperation::SearchElementTextVectors {
                project_root: self.root().into(),
                query: vec![8.0, 1.0],
                k: 1_000,
                engine_id: "test-vectorizer".into(),
                model: Some(model.into()),
            },
        ) else {
            panic!("element text vector search");
        };
        found.into_iter().map(|result| result.id).collect()
    }
}

fn fingerprint(content: &str) -> String {
    format!("fp1:0000000000000000:{content}")
}

fn ids(expected: &[&str]) -> BTreeSet<String> {
    expected.iter().map(|id| id.to_string()).collect()
}

/// A project with one long and one short function, and a function whose file is gone.
fn code_project() -> Project {
    let project = Project::new();
    let source = format!(
        "/// Sums rows.\nfn big() {{\n    {}\n}}\nfn small() {{}}\n",
        "x".repeat(500)
    );
    std::fs::write(project.folder.path().join("a.rs"), source).unwrap();
    project.sync(vec![
        project.element("big", "function", "a.rs", (2, 4)),
        project.element("small", "function", "a.rs", (5, 5)),
        project.element("gone", "function", "gone.rs", (1, 9)),
    ]);
    project
}

#[test]
fn local_projects_store_content_vectors_for_large_elements_and_no_name_vectors() {
    let project = code_project();
    let texts = project.cycle();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].starts_with("big (function in a.rs)\n/// Sums rows.\nfn big() {"),
        "{texts:?}"
    );
    assert_eq!(project.content_vector_ids("model-a"), ids(&["big"]));
    let names = execute(
        &project.app,
        SemanticOperation::SearchElementNameVectors {
            project_root: project.root().into(),
            query: vec![8.0, 1.0],
            k: 100,
            engine_id: "test-vectorizer".into(),
            model: Some("model-a".into()),
        },
    );
    assert!(matches!(names, SemanticResult::ElementVectorSearch(found) if found.is_empty()));
}

#[test]
fn a_new_model_embeds_everything_again_but_an_outage_does_not() {
    let project = code_project();
    assert_eq!(project.cycle().len(), 1);

    project
        .app
        .plugin_endpoints()
        .clear_plugin_vectorizer()
        .unwrap();
    project
        .app
        .plugin_endpoints()
        .run_change_hook_cycle(2)
        .unwrap();
    project.use_model("model-a", None);
    assert!(project.cycle().is_empty(), "nothing changed in the outage");

    project.use_model("model-b", None);
    assert_eq!(project.cycle().len(), 1);
    assert_eq!(project.content_vector_ids("model-b"), ids(&["big"]));
    let SemanticResult::ChangeHookRegistrations(hooks) =
        execute(&project.app, SemanticOperation::ChangeHookRegistrations)
    else {
        panic!("change-hook registrations");
    };
    let vector_hooks = hooks
        .iter()
        .filter(|hook| hook.hook_name.starts_with(VECTOR_HOOK_PREFIX))
        .count();
    assert_eq!(vector_hooks, 1, "the hook of the old model is removed");
}

#[test]
fn converted_documents_are_embedded_from_their_stored_markdown() {
    let project = Project::new();
    let body = "Coastal water. ".repeat(40);
    let elements = |version: &str| {
        let mut file = project.element("file", "file", "report.pdf", (1, 5));
        file.metadata = json!({"indexer_metadata": {"markdown_alias": {
            "content": format!("# Report\n\n## Results\n{body}\n")
        }}});
        let mut chapter = project.element("chapter", "markdown_section", "report.pdf", (1, 4));
        chapter.parent_element_id = Some("file".into());
        let mut results = project.element("results", "markdown_section", "report.pdf", (3, 4));
        results.parent_element_id = Some("chapter".into());
        results.content_fingerprint = Some(fingerprint(version));
        vec![file, chapter, results]
    };
    // Not a PDF: reading or converting this file would not give the stored text.
    std::fs::write(project.folder.path().join("report.pdf"), "y".repeat(900)).unwrap();
    project.sync(elements("first"));
    assert_eq!(project.cycle().len(), 3);
    assert_eq!(
        project.content_vector_ids("model-a"),
        ids(&["chapter", "file", "results"])
    );

    // Only the inner section changes, so its text comes from the file two parents up.
    project.sync(elements("second"));
    let texts = project.cycle();
    assert_eq!(texts.len(), 1, "{texts:?}");
    let expected = "results (markdown_section in report.pdf)\n## Results\nCoastal water.";
    assert!(texts[0].starts_with(expected), "{texts:?}");
}

#[test]
fn html_sections_use_the_visible_text_of_their_own_section() {
    let project = Project::new();
    let page = format!(
        "<h2>A</h2><p>{}</p><h2>B</h2><p>{}</p>",
        "alpha ".repeat(90),
        "beta ".repeat(90)
    );
    std::fs::write(project.folder.path().join("a.html"), &page).unwrap();
    let sections = lumvise_project_indexer::html_section_texts(&page).unwrap();
    let mut current = project.element("current", "html_section", "a.html", (1, 1));
    current.content_fingerprint = Some(sections[1].content_fingerprint.clone());
    // Its indexed content is no longer in the file.
    let outdated = project.element("outdated", "html_section", "a.html", (1, 1));
    project.sync(vec![current, outdated]);
    let texts = project.cycle();
    assert_eq!(texts.len(), 1, "{texts:?}");
    assert!(
        texts[0].starts_with("current (html_section in a.html)\nB beta beta"),
        "{texts:?}"
    );
}

#[test]
fn changes_while_embedding_are_embedded_again_without_failing_the_batch() {
    let project = Project::new();
    let source = format!("fn big() {{\n    {}\n}}\n", "x".repeat(500));
    std::fs::write(project.folder.path().join("a.rs"), source).unwrap();
    let mut changed = project.element("big", "function", "a.rs", (1, 3));
    changed.content_fingerprint = Some(fingerprint("edited"));
    let other = project.element("other", "function", "a.rs", (1, 3));
    let semantic = Arc::clone(&project.app.semantic);
    let root = project.root().to_owned();
    project.sync(vec![
        project.element("big", "function", "a.rs", (1, 3)),
        other.clone(),
    ]);
    let note = |text: &str| SemanticOperation::UpsertArtifact {
        artifact: artifact_in("note", "other", text),
        media_type: "text/plain".into(),
    };
    execute(&project.app, note("first text"));
    let edited_note = note("edited text");
    project.use_model(
        "model-a",
        Some(Box::new(move || {
            semantic
                .execute(
                    SemanticOperation::SyncStructure {
                        project_root: root,
                        elements: vec![changed, other],
                        relationships: vec![],
                    },
                    &InvocationControl::sixty_seconds(),
                )
                .unwrap();
            semantic
                .execute(edited_note, &InvocationControl::sixty_seconds())
                .unwrap();
        })),
    );
    let texts = project.cycle();
    // Three texts at first, then only the edited function and the edited note.
    assert_eq!(texts.len(), 5, "{texts:?}");
    assert!(texts.contains(&"edited text".to_string()));
    assert_eq!(
        project.content_vector_ids("model-a"),
        ids(&["big", "other"])
    );
}

#[test]
fn a_file_edited_since_it_was_indexed_gets_no_vector_from_its_old_line_numbers() {
    let project = code_project();
    let mut file = project.element("file", "file", "a.rs", (1, 5));
    file.metadata = json!({"indexer_metadata": {"source_digest_sha256": "of the indexed version"}});
    let mut big = project.element("big", "function", "a.rs", (2, 4));
    big.parent_element_id = Some("file".into());
    project.sync(vec![file, big]);
    assert!(project.cycle().is_empty());
}

/// The indexed version of `a.rs`: a file with `count` functions on the same lines.
fn indexed_file(project: &Project, count: usize) -> (String, Vec<SemanticElement>) {
    use sha2::{Digest, Sha256};
    let source = format!("fn big() {{\n    {}\n}}\n", "x".repeat(500));
    let mut file = project.element("file", "file", "a.rs", (1, 1));
    file.metadata = json!({"indexer_metadata": {
        "source_digest_sha256": hex::encode(Sha256::digest(&source))
    }});
    let functions = (0..count).map(|number| {
        let mut function = project.element(&format!("f{number}"), "function", "a.rs", (1, 3));
        function.parent_element_id = Some("file".into());
        function
    });
    let elements = std::iter::once(file).chain(functions).collect();
    (source, elements)
}

#[test]
fn a_file_that_returns_to_its_indexed_content_is_embedded_without_a_new_change() {
    for unreadable in [Some("other content"), None] {
        let project = Project::new();
        let path = project.folder.path().join("a.rs");
        let (source, elements) = indexed_file(&project, 1);
        if let Some(content) = unreadable {
            std::fs::write(&path, content).unwrap();
        }
        project.sync(elements.clone());
        assert!(project.cycle().is_empty(), "{unreadable:?}");

        std::fs::write(&path, source).unwrap();
        project.sync(elements);
        assert_eq!(project.cycle().len(), 1, "{unreadable:?}");
        assert_eq!(project.content_vector_ids("model-a"), ids(&["f0"]));
        assert!(project.cycle_at(100_000).is_empty(), "embedded only once");
    }
}

#[test]
fn skipped_elements_are_retried_in_batches() {
    let project = Project::new();
    let (source, elements) = indexed_file(&project, 2 * HOOK_BATCH_SIZE);
    project.sync(elements);
    assert!(project.cycle().is_empty());
    std::fs::write(project.folder.path().join("a.rs"), source).unwrap();
    // The file element itself is too short for a vector but takes a place in one batch.
    let embedded = [2, 3, 4].map(|now| project.cycle_at(now).len());
    assert!(embedded.iter().all(|count| *count <= HOOK_BATCH_SIZE));
    assert_eq!(embedded.iter().sum::<usize>(), 2 * HOOK_BATCH_SIZE);
}

#[test]
fn a_file_that_stays_missing_is_looked_up_ever_more_rarely_until_it_is_removed() {
    use std::sync::atomic::Ordering::Relaxed;
    let mut project = Project::new();
    let (_, mut elements) = indexed_file(&project, 1);
    // Keeps the project, and so its hook, after the missing file is removed from the index.
    std::fs::write(project.folder.path().join("b.rs"), "fn b() {}\n").unwrap();
    let remaining = project.element("b", "function", "b.rs", (1, 1));
    elements.push(remaining.clone());
    project.sync(elements);
    project.cycle_at(0);
    let counted = counted_semantic(Arc::clone(&project.app.semantic));
    project.app.semantic = counted.clone();
    let lookups_in_hour = |hour: i64| {
        let before = counted.element_batches.load(Relaxed);
        for second in (0..3_600).step_by(10) {
            assert!(project.cycle_at(hour * 3_600 + second + 10).is_empty());
        }
        counted.element_batches.load(Relaxed) - before
    };
    let first_hour = lookups_in_hour(0);
    assert!((1..=20).contains(&first_hour), "{first_hour}");
    assert!((1..=2).contains(&lookups_in_hour(3)));

    project.sync(vec![remaining]);
    lookups_in_hour(4);
    assert_eq!(lookups_in_hour(5), 0, "removed elements are forgotten");
}

#[test]
fn a_file_whose_indexed_version_has_no_text_is_not_read_again() {
    use sha2::{Digest, Sha256};
    use std::sync::atomic::Ordering::Relaxed;
    let mut project = Project::new();
    // As indexed when the conversion of a document fails.
    let bytes = b"%PDF-1.7 \xff\xfe";
    std::fs::write(project.folder.path().join("a.pdf"), bytes).unwrap();
    let mut document = project.element("document", "document", "a.pdf", (1, 1));
    document.metadata = json!({"indexer_metadata": {
        "source_digest_sha256": hex::encode(Sha256::digest(bytes)),
        "extraction": {"status": "unsupported"},
        "markdown_alias": {"status": "unavailable", "reason": "encrypted"},
    }});
    project.sync(vec![document]);
    assert!(project.cycle_at(0).is_empty());
    let counted = counted_semantic(Arc::clone(&project.app.semantic));
    project.app.semantic = counted.clone();
    assert!(project.cycle_at(100_000).is_empty());
    assert_eq!(counted.element_batches.load(Relaxed), 0);
}

#[test]
fn a_project_on_an_unmounted_disk_is_embedded_once_it_is_back() {
    let project = code_project();
    let elsewhere = tempfile::tempdir().unwrap();
    let away = elsewhere.path().join("project");
    std::fs::rename(project.folder.path(), &away).unwrap();
    project
        .app
        .plugin_endpoints()
        .run_change_hook_cycle(1)
        .unwrap();
    std::fs::rename(&away, project.folder.path()).unwrap();
    assert_eq!(project.cycle().len(), 1);
}

#[test]
fn one_cycle_works_off_a_backlog_of_several_batches() {
    let project = code_project();
    let names = (0..3 * HOOK_BATCH_SIZE / 2)
        .map(|number| format!("part{number}"))
        .collect::<Vec<_>>();
    let mut elements = Vec::new();
    for revision in names.chunks(HOOK_BATCH_SIZE / 2) {
        elements.extend(
            revision
                .iter()
                .map(|name| project.element(name, "function", "a.rs", (2, 4))),
        );
        project.sync(elements.clone());
    }
    assert_eq!(project.cycle().len(), names.len());
}

#[test]
fn an_interrupted_batch_continues_after_its_last_stored_chunk() {
    let project = Project::new();
    let source = format!("fn big() {{\n    {}\n}}\n", "x".repeat(500));
    std::fs::write(project.folder.path().join("a.rs"), source).unwrap();
    let names = (0..300)
        .map(|number| format!("e{number:03}"))
        .collect::<Vec<_>>();
    project.sync(
        names
            .iter()
            .map(|name| project.element(name, "function", "a.rs", (1, 3)))
            .collect(),
    );
    project
        .app
        .plugin_endpoints()
        .set_plugin_vectorizer(Box::new(FailsAfterFirstChunk(Mutex::new(HOOK_BATCH_SIZE))))
        .unwrap();
    project
        .app
        .plugin_endpoints()
        .run_change_hook_cycle(1)
        .unwrap();
    assert_eq!(
        project.content_vector_ids("test-model").len(),
        HOOK_BATCH_SIZE
    );

    project.use_model("test-model", None);
    let texts = project.cycle();
    assert_eq!(texts.len(), 300 - HOOK_BATCH_SIZE);
    assert!(texts[0].starts_with("e128 "), "{}", texts[0]);
    assert_eq!(
        project.content_vector_ids("test-model"),
        names.into_iter().collect()
    );
}

/// Holds how many more texts it embeds.
struct FailsAfterFirstChunk(Mutex<usize>);

impl ArtifactTextVectorizer for FailsAfterFirstChunk {
    fn vectorize_artifact_text(
        &self,
        text: &str,
        task: lumvise_db_core::TextEmbeddingTask,
    ) -> lumvise_db_core::Result<ArtifactTextVector> {
        TestVectorizer.vectorize_artifact_text(text, task)
    }

    fn vectorize_artifact_texts(
        &self,
        texts: &[&str],
        task: lumvise_db_core::TextEmbeddingTask,
    ) -> lumvise_db_core::Result<Vec<ArtifactTextVector>> {
        let mut left = self.0.lock().unwrap();
        *left = left
            .checked_sub(texts.len())
            .ok_or_else(|| lumvise_db_core::DbError::vectorizer("stopped"))?;
        texts
            .iter()
            .map(|text| self.vectorize_artifact_text(text, task))
            .collect()
    }
}
