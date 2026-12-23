use super::*;
use std::collections::BTreeSet;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};

const ELEMENTS: usize = 300;

/// Embeds like `TestVectorizer` until its text budget is spent, then fails.
struct BudgetVectorizer {
    remaining: Arc<AtomicUsize>,
}
impl ArtifactTextVectorizer for BudgetVectorizer {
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
        let left = self.remaining.load(SeqCst);
        if texts.len() > left {
            return Err(lumvise_db_core::DbError::vectorizer("budget spent"));
        }
        self.remaining.store(left - texts.len(), SeqCst);
        texts
            .iter()
            .map(|text| TestVectorizer.vectorize_artifact_text(text, task))
            .collect()
    }
}

fn id(number: usize) -> String {
    format!("e{number:03}")
}

fn stored_element_ids(app: &crate::AppCore) -> BTreeSet<String> {
    let SemanticResult::ElementVectorSearch(results) = execute(
        app,
        SemanticOperation::SearchElementNameVectors {
            project_root: ONLINE_ROOT.into(),
            query: vec![8.0, 1.0],
            k: 10_000,
            engine_id: "test-vectorizer".into(),
            model: Some("test-model".into()),
        },
    ) else {
        panic!("element vector search");
    };
    results.into_iter().map(|result| result.id).collect()
}

fn stored_artifact_ids(app: &crate::AppCore) -> BTreeSet<String> {
    let SemanticResult::ArtifactVectorSearch(results) = execute(
        app,
        SemanticOperation::SearchArtifactTextVectors {
            project_root: ONLINE_ROOT.into(),
            query: vec![8.0, 1.0],
            k: 10_000,
            engine_id: "test-vectorizer".into(),
            model: Some("test-model".into()),
        },
    ) else {
        panic!("artifact vector search");
    };
    results.into_iter().map(|result| result.id).collect()
}

fn vector_watermark(app: &crate::AppCore) -> i64 {
    let SemanticResult::ChangeHookRegistrations(registrations) =
        execute(app, SemanticOperation::ChangeHookRegistrations)
    else {
        panic!("change-hook registrations");
    };
    registrations
        .into_iter()
        .find(|registration| registration.hook_name.starts_with(VECTOR_HOOK_PREFIX))
        .expect("vector hook registration")
        .watermark
}

#[test]
fn one_revision_group_stores_each_chunk_before_the_batch_is_acknowledged() {
    let app = crate::AppCore::in_memory().expect("app");
    let sync = |prefix: &str| {
        execute(
            &app,
            SemanticOperation::SyncStructure {
                project_root: ONLINE_ROOT.into(),
                elements: (0..ELEMENTS)
                    .map(|number| {
                        element_in(ONLINE_ROOT, &id(number), &format!("{prefix} {number}"))
                    })
                    .collect(),
                relationships: vec![],
            },
        );
    };
    sync("draft");
    // One artifact in the first chunk and one in the last chunk. Upserting an
    // artifact re-dirties its owner, so the final commit below puts all 300
    // elements back into one revision group that the dirty batch cannot page.
    for (artifact_id, owner) in [("artifact-first", 0), ("artifact-last", ELEMENTS - 1)] {
        execute(
            &app,
            SemanticOperation::UpsertArtifact {
                artifact: artifact_in(artifact_id, &id(owner), "body"),
                media_type: "text/plain".into(),
            },
        );
    }
    sync("final");
    // Budget: the first chunk's 128 names plus its one artifact.
    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(BudgetVectorizer {
            remaining: Arc::new(AtomicUsize::new(HOOK_BATCH_SIZE + 1)),
        }))
        .expect("failing vectorizer");
    let failed = app
        .plugin_endpoints()
        .run_change_hook_cycle(1)
        .expect("cycle isolates the failure");
    assert!(
        failed.hooks.is_empty(),
        "failed batch must not report a run"
    );

    assert_eq!(
        stored_element_ids(&app),
        (0..HOOK_BATCH_SIZE).map(id).collect::<BTreeSet<_>>(),
        "the first chunk is searchable although the batch failed"
    );
    assert_eq!(
        stored_artifact_ids(&app),
        BTreeSet::from(["artifact-first".to_string()])
    );
    assert_eq!(
        vector_watermark(&app),
        0,
        "failed batch must not advance the watermark"
    );

    app.plugin_endpoints()
        .set_plugin_vectorizer(Box::new(TestVectorizer))
        .expect("working vectorizer");
    let report = app
        .plugin_endpoints()
        .run_change_hook_cycle(2)
        .expect("retry cycle");
    let run = vector_run_for(&report);
    assert_eq!(run.delivered, ELEMENTS);
    assert!(run.acknowledged);
    assert_eq!(
        stored_element_ids(&app),
        (0..ELEMENTS).map(id).collect::<BTreeSet<_>>()
    );
    assert_eq!(
        stored_artifact_ids(&app),
        BTreeSet::from(["artifact-first".to_string(), "artifact-last".to_string()])
    );
    assert!(
        vector_watermark(&app) > 0,
        "acknowledged batch advances the watermark"
    );
}
