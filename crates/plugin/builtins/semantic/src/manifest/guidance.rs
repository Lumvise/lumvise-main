//! Owns agent guidance carried by Semantic's signed descriptions.
//! Manifest builders consume this table; query behavior and schemas stay elsewhere.

const EXPORT_GUIDANCE: &[(&str, &str)] = &[
    (
        "resolve_revision_families",
        "Resolve explicitly requested element and artifact families in one project_root and selection_id. Returns selected IDs and the captured commit; an absent mapping means no selected family member. Supply expected_commit_version to fence multi-read observations. This read does not pin content, rewrite exact citations or refresh a producer's editing base.",
    ),
    (
        "observe_index_base",
        "Capture current working/local revision IDs and owned connection IDs for an explicit project_root, provider_instance_id, paths and artifact_ids before preparing a verified edit. Empty paths covers that provider. This read returns an observation, not graph bodies or historical access. Callers must preserve the original editing base, freeze input durably and replay it unchanged. A current server observation does not establish the base of stale local files; filesystem indexers use the existing project.index checkpoint owner. Never refresh this observation to authorize a rejected or interrupted edit.",
    ),
    (
        "manifest",
        "Inspect Semantic's packaged export IDs. Invoke only tools present in the enabled tool catalog; this manifest does not enable other plugins.",
    ),
    (
        "graph_providers",
        "List indexed project roots. Choose the exact projectRoot for the current checkout before project-scoped queries; display names and content fingerprints are not project identity.",
    ),
    (
        "get_semantic_tree",
        "Discover project containment with explicit project_root, then retain this project's semantic_element_id values. max_depth defaults to 3; depth_limited marks this bounded view. Agent workflow: locate the owner, inspect get_dependency_tree/trace_path and get_git_impact, read current source and check_index_coverage before editing. Verify changes with focused tests and refresh through the supported compiled project indexer; never fabricate ingest batches. This tree shows indexed structure, not proof that current source is fresh.",
    ),
    (
        "get_dependency_tree",
        "Inspect indexed dependencies, dependents, or both breadth-first for an existing semantic_element_id from the current project. This ID-only request has no project_root field: verify returned project_root. Include descendants when assessing module impact. Budget-bounded to max_nodes (default 2000, range 1..20000), counting the root and repeat_of references; max_depth still applies. Each element is expanded once; repeats retain their edges and cycle markers with empty children. If truncated is true, truncated_at_depth is the shallowest omitted child depth (root is 0). Continue by querying again with semantic_element_id from a node marked children_truncated, or raise max_nodes. Missing or cyclic branches require investigation, not assumptions of complete call resolution.",
    ),
    (
        "get_element_at_location",
        "Resolve a 1-based source line to indexed semantic owners using explicit project_root and path. Inspect candidates before choosing the narrowest anchor; indexed line ranges may lag current source.",
    ),
    (
        "search_semantic_elements",
        "Find indexed owners by semantic or lexical search with explicit project_root. Live graph reads permit mixed old/new entries during indexing without waiting for the publication gate. Inspect mode/index_state; use revision observations for writes. An empty or stale index does not prove the code is absent. Treat missing matches as inconclusive while indexing.",
    ),
    (
        "rebuild_search_index",
        "Start a durable search-vector rebuild with action start, a stable operation_id, explicit project_root and mode full/names/text; paths are valid only for text. Continue pending work with action continue and the returned run_id/expected_revision. Cancel cooperatively with action cancel; already published complete elements remain. Retry the same start ID/body after a lost acknowledgement. Inspect status, progress, failures and index_state: a pending call is not completion, and source/model changes conflict the run. Text chunks are published only as complete sections; staged chunks remain invisible. This does not parse changed source; refresh static relationships through the source indexer first.",
    ),
    (
        "ingest_index_batch",
        "Persist genuine source-indexer output for explicit project_root/provider_instance_id. Use the supported compiled project indexer with compiler-derived evidence where available; never fabricate semantic IDs, ranges, fingerprints, or relationships from an agent summary. Single batches and the first of consistent snapshot pages require revision_observation captured before preparing the edit; never adopt a fresh head to authorize stale input. replace_paths/removed_paths define the owned scope. Both forms publish conditionally and return exact accepted revision remaps or a conflict. Retry the identical frozen request; an unpaged request has a stable derived job ID. Keep workflow tasks and human notes out of source-index batches.",
    ),
    (
        "record_index_log",
        "Record an indexer's actual progress/error evidence with explicit project_root and provider_instance_id. A recorded status is bookkeeping, not a source refresh or proof of completed ingestion.",
    ),
    (
        "latest_index_log",
        "Read latest indexing progress for explicit project_root and, when known, provider_instance_id. Check status, errors and completion evidence before relying on indexed results; timestamps alone do not establish source freshness.",
    ),
    (
        "semantic_graph",
        "Project indexed nodes/edges for explicit projectRoot, targetPath and granularity. Use includeFirstNeighbors/includeExternal when inspecting nearby impact; this renderer projection is not a complete source or compiler call graph.",
    ),
    (
        "project_element_counts",
        "Count indexed elements for explicit project_root. Use counts to diagnose missing coverage, not to infer that current checkout files were fully parsed.",
    ),
    (
        "semantic_context",
        "Read full-fidelity elements, relationships or artifacts from one indexed project snapshot with explicit project_root. Select record_kind and optionally root_element_id/include_descendants; inspect commit_version/published_at rather than treating indexed records as current source.",
    ),
    (
        "create_semantic_snapshot",
        "Start a semantic PZ snapshot for explicit project_root. Track its operation_id with semantic_snapshot_status; acceptance alone is not successful snapshot completion. This exports existing semantic state, not a source reindex.",
    ),
    (
        "semantic_snapshot_status",
        "Inspect the operation_id returned by snapshot creation for progress, completion or failure. Restore the originating project context before using the result; this ID-only request does not take project_root.",
    ),
    (
        "cancel_semantic_snapshot",
        "Request cancellation of a known snapshot operation_id. Check status afterward; cancellation is not evidence of a completed usable snapshot.",
    ),
    (
        "http_semantic_context",
        "HTTP envelope adapter for semantic_context. Put explicit project_root and record_kind in the JSON body; interpret snapshot revision and root scope as on the MCP read.",
    ),
    (
        "http_search_context",
        "HTTP envelope adapter for semantic element search. Put explicit project_root/query in the JSON body and inspect search mode/index_state.",
    ),
    (
        "http_semantic_relationship_tree",
        "HTTP envelope adapter for dependency-tree reads. Supply a semantic_element_id discovered in the current project in the JSON body and verify returned project_root.",
    ),
    (
        "trigger.semantic_element_upserted",
        "Runtime-delivered element-change trigger maintains search vectors for actual indexed records. Agents should refresh via the compiled indexer, not synthesize storage-trigger deliveries.",
    ),
    (
        "trigger.semantic_artifact_upserted",
        "Runtime-delivered artifact-change trigger maintains search vectors for existing indexed artifacts. It is not an agent task/checkpoint write interface.",
    ),
];

const ANALYSIS_GUIDANCE: &[(&str, &str)] = &[
    (
        "search_graph",
        "Search reads the live graph without waiting for an import commit. Live graph reads permit mixed old/new entries; commit_version is the last completed publication watermark, not a frozen result set. Pagination may shift during indexing. Inspect tree/dependencies and source before editing; use revision observations for writes. Treat missing matches as inconclusive while indexing.",
    ),
    (
        "get_code_snippet",
        "Inspect index_matches_source: false or unknown means indexed ranges/fingerprints do not establish current-source agreement. Refresh with the compiled project indexer before trusting stale ownership or impact.",
    ),
    (
        "search_code",
        "Search reads live graph ownership and current worktree text without waiting for an import commit. Live graph reads permit mixed old/new entries and shifting pages during indexing. commit_version fences completed publications only. Inspect failures/failure_count and source_revision before trusting ownership. Treat missing matches as inconclusive while indexing.",
    ),
    (
        "get_graph_schema",
        "Choose relationship_labels from observed kinds/labels before tracing impact. Static resolution is syntax-derived; runtime-origin edges are observations, not compiler proof.",
    ),
    (
        "trace_path",
        "Use inbound for callers/impact, outbound for dependencies, or both. Empty relationship_labels includes all non-containment relationships; missing edges/unknown receivers are not proof of no callers.",
    ),
    (
        "get_git_impact",
        "Set the intended base (default HEAD), inspect unindexed_paths and transitive inbound impact, then read current source and run affected tests. File-level impact is conservative and limited by index coverage.",
    ),
    (
        "get_graph_metrics",
        "Treat dead-code candidates as hypotheses: entrypoints, callbacks, macros and unresolved references may be live. Confirm with source, compiler diagnostics and tests before deletion.",
    ),
    (
        "check_index_coverage",
        "Inspect parser status, syntax recovery and unresolved/ambiguous references before trusting impact. Unknown metadata needs reindexing through the compiled project indexer; unresolved external/receiver references are not dead-code proof.",
    ),
    (
        "ingest_runtime_trace",
        "Submit only measured calls between active IDs in this project, with positive counts and a trace_id. Reusing trace_id replaces its observation set; it does not repair or replace the static source index.",
    ),
];

pub(super) fn description(id: &str) -> &'static str {
    EXPORT_GUIDANCE
        .iter()
        .find(|(export_id, _)| *export_id == id)
        .map(|(_, guidance)| *guidance)
        .unwrap_or_else(|| {
            panic!("missing Semantic guidance for `{id}`; expected a signed export ID")
        })
}

pub(crate) fn analysis_description(id: &str, existing: &str) -> String {
    let guidance = ANALYSIS_GUIDANCE
        .iter()
        .find(|(export_id, _)| *export_id == id)
        .map(|(_, guidance)| *guidance)
        .unwrap_or_else(|| {
            panic!("missing Semantic analysis guidance for `{id}`; expected a signed export ID")
        });
    format!("{existing} Use explicit project_root. {guidance}")
}
