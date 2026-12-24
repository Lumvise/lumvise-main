//! Local citation claims share the existing graph/SQL selection commit boundary.
use super::*;
use lumvise_semantic_revisions::citation_retention_keys;

// Local has one owning profile; remote adapters must supply their verified account subject.
const LOCAL_CITATION_ACTOR: &str = "local";

impl SemanticStorage<'_> {
    pub(crate) fn acquire_citation_retention(
        &self,
        request: &SemanticCitationRetentionAcquire,
    ) -> Result<SemanticRevisionPublicationOutcome> {
        let keys =
            citation_retention_keys(&request.project_id, LOCAL_CITATION_ACTOR, &request.intent)?;
        let change = SelectionChange {
            project_root: &request.project_root,
            selection_id: &keys.selection_id,
            source_context: &request.source_context,
            operation_ids: vec![&keys.acquisition_id, &keys.release_id],
            records: &request.records,
            connection_ids: &[],
        };
        self.commit_selection_plan(&change, |state, timestamp, commit| {
            state.plan_citation_acquisition(request, LOCAL_CITATION_ACTOR, timestamp, commit)
        })
    }

    pub(crate) fn release_citation_retention(
        &self,
        request: &SemanticCitationRetentionRelease,
    ) -> Result<SemanticRevisionPublicationOutcome> {
        let keys =
            citation_retention_keys(&request.project_id, LOCAL_CITATION_ACTOR, &request.intent)?;
        let change = SelectionChange {
            project_root: &request.project_root,
            selection_id: &keys.selection_id,
            // The claim keeps the context it was acquired in; pins do not compete for contexts.
            source_context: "",
            operation_ids: vec![&keys.acquisition_id, &keys.release_id],
            records: &[],
            connection_ids: &[],
        };
        self.commit_selection_plan(&change, |state, timestamp, commit| {
            state.plan_citation_release(request, LOCAL_CITATION_ACTOR, timestamp, commit)
        })
    }
}
