//! Signed document export descriptors. Storage and document rules stay elsewhere.

use serde_json::{Value, json};

pub(crate) const EXPORTS: &[(&str, &str)] = &[
    ("get_document_hook", "Read memory document hook"),
    ("document.get_hook", "Assistant memory document hook read"),
    ("configure_document_hook", "Configure memory document hook"),
    (
        "document.configure_hook",
        "Assistant memory document hook configuration",
    ),
    ("resolve_document_space", "Resolve caller document space"),
    ("document.space", "Assistant persistent document space"),
    (
        "resolve_document_reference",
        "Read qualified document reference",
    ),
    ("document.reference", "Assistant qualified reference read"),
    ("create_document", "Create independent document"),
    ("document.create", "Assistant document create"),
    ("get_document", "Read independent document"),
    ("document.get", "Assistant document read"),
    ("update_document", "Update independent document"),
    ("document.update", "Assistant document update"),
    ("list_documents", "List independent documents"),
    ("document.list", "Assistant document list"),
    ("search_documents", "Search document content"),
    ("document.search", "Assistant document search"),
    ("delete_document", "Delete independent document"),
    ("document.delete", "Assistant document delete"),
];

pub(crate) fn description(id: &str) -> Option<&'static str> {
    match id {
        "get_document_hook" | "document.get_hook" => Some(
            r#"Read the maintenance hook of a context or report in your memory space. Assistant sessions use document.get_hook and document.configure_hook. project_root is that space's root from resolve_document_space (MCP: purpose current_project; Assistant: self), not a source project's path; source-project reports use the Hooks tab or Agents automation watches (configure_automation_watch). Returns hook (null when none) with revision (pass it as expected_hook_revision to configure_document_hook), enabled, status (pending, ready, disabled, blocked), settings and watch, plus the document, whose revision and semantic_element_id enabling needs. Ownership comes from the host."#,
        ),
        "configure_document_hook" | "document.configure_hook" => Some(
            r#"Configure or disable maintenance of a context/report in your memory space. Assistant sessions use document.get_hook/document.configure_hook. Resolve project_root with resolve_document_space (MCP: current_project; Assistant: self); source-project reports use the Hooks tab or Agents automation watches. Use stable operation_id; expected_hook_revision is null initially, otherwise hook.revision from get_document_hook. Enable with expected_revision and expected_semantic_element_id from fresh get_document, settings.objective and propagation (static after_updates, dynamic cause, or scheduled). Optional interval schedule requires every_seconds >=60. linked_inputs selects direct document references (omitted: all; []: none). Disable needs no source read and fences queued writes; human edits hold publication. Example: {"operation_id":"h1","project_root":"<memory root>","document_id":"doc","expected_hook_revision":null,"expected_revision":3,"expected_semantic_element_id":"<locator>","enabled":true,"settings":{"objective":"Keep this current.","propagation":{"mode":"static","after_updates":1}}}"#,
        ),
        "resolve_document_reference" | "document.reference" => Some(
            "Read a source element, Knowledge artifact or document through its authorized project. Selected mode follows that named selection; exact mode never substitutes newer content. The returned reference includes canonical authority and lineage plus the exact observed identity/edit version. Copy it into a qualified document reference to retain evidence on save. A read alone does not pin evidence. Missing and pruned remain explicit; never refresh a saved edit token silently.",
        ),
        "resolve_document_space" | "document.space" => Some(
            "Resolve your host-authorized persistent memory space: MCP callers use purpose current_project; Assistant and agent callers use purpose self. Use the returned project_root with the existing context/report document tools. Memory survives separate conversations and application restarts. Ownership and project restrictions come from the host, never from tool arguments. Unbound caller scopes fail without creating a space.",
        ),
        "create_document" | "document.create" => Some(
            "Create an independent project document without a source-file anchor. Supply a stable document_id, project_root, document_kind, title and content. Use report for Markdown reports, context for reference notes, and canvas for Canvas-owned scene content. Optional references cite sources, artifacts or other documents without giving those targets ownership. For a working artifact citation, copy edit_version from the original get_knowledge or list_knowledge read into its reference; stale or missing edit versions fail without saving. Write links as Markdown so readers can open them: [label](lumvise://element/ENCODED_ID) for source files and code (resolve the ID with get_element_at_location or search_semantic_elements), [label](lumvise://document/ENCODED_ID), [label](lumvise://artifact/ENCODED_ID?edit_version=N), [label](lumvise://canvas/ENCODED_ID) and [label](https://...) for web pages. ENCODED_ID is the percent-encoded ID. Plain `code` paths and bare URLs are not clickable.",
        ),
        "get_document" | "document.get" => Some(
            "Read a document by its discovered document_id and exact project_root. The result includes its independent identity, content, grouping path, optional references and current revision. Read before editing; preserve human text and workflow metadata.",
        ),
        "update_document" | "document.update" => Some(
            "Update supplied document fields after a fresh get_document. Pass expected_revision and expected_semantic_element_id from that read; stale revisions fail without writing. Unspecified fields remain. Organization path changes do not move source files. Preserve human edits and references; read back to verify a save. Keep each artifact reference edit_version from the originally read body; never refresh it silently while saving. Write links as Markdown so readers can open them: [label](lumvise://element/ENCODED_ID) for source files and code (resolve the ID with get_element_at_location or search_semantic_elements), [label](lumvise://document/ENCODED_ID), [label](lumvise://artifact/ENCODED_ID?edit_version=N), [label](lumvise://canvas/ENCODED_ID) and [label](https://...) for web pages. ENCODED_ID is the percent-encoded ID. Plain `code` paths and bare URLs are not clickable.",
        ),
        "list_documents" | "document.list" => Some(
            "List independent documents in an exact project, optionally filtered by document_kind, query and include_inactive. Without a project, list accessible source projects and exclude private document spaces. Reports do not need source anchors; private spaces require an explicit authorized scope. Agents receive at most the first 1,000 characters of each content: content_truncated marks a cut text and content_length its full length. Read the whole document with get_document before you quote or edit it.",
        ),
        "search_documents" | "document.search" => Some(
            "Search up to 10 independent documents by ID, title, content, path or tags. Each result includes its numeric score. Use project_root and document_id together to identify a document across projects. Inspect mode to distinguish lexical and vector retrieval. Use list_documents for a complete inventory. Agents receive at most the first 1,000 characters of each content: content_truncated marks a cut text and content_length its full length. Read the whole document with get_document before you quote or edit it.",
        ),
        "delete_document" | "document.delete" => Some(
            "Remove the document revision you read in its exact project scope. Pass expected_revision and expected_semantic_element_id from that read; stale deletion fails. Reuse operation_id only for an identical retry. A minimal deletion identity remains; wanted historical content follows retention and pins. Removing a citation target never implicitly deletes another report.",
        ),
        _ => None,
    }
}

pub(super) fn object(required: &[&str], properties: Value) -> Value {
    json!({"type": "object", "required": required, "properties": properties, "additionalProperties": false})
}

fn kind() -> Value {
    json!({"type": "string", "enum": ["report", "canvas", "ruleset", "mission_log", "context"]})
}

pub(super) fn project_identity_schema() -> Value {
    lumvise_contracts::KnowledgeProjectIdentity::input_schema()
}

fn access_schema() -> Value {
    object(
        &["space_id", "required_projects"],
        json!({"space_id":{"type":"string"},
        "required_projects":{"type":"array", "items":project_identity_schema()}}),
    )
}

pub(super) fn space_schema() -> Value {
    object(
        &[
            "space_id",
            "space_kind",
            "project_root",
            "principal_id",
            "security_domain",
            "storage_authority",
            "shared_project",
            "revision",
        ],
        json!({
        "space_id":{"type":"string"}, "space_kind":{"enum":["assistant", "agent", "mcp_project"]},
        "project_root":{"type":"string"}, "principal_id":{"type":"string"},
        "security_domain":{"type":"string"}, "storage_authority":{"type":"string"},
        "shared_project":{"anyOf":[project_identity_schema(), {"type":"null"}]},
        "revision":{"type":"integer", "minimum":1}}),
    )
}

fn reference() -> Value {
    lumvise_contracts::KnowledgeDocumentReference::input_schema()
}

fn fields() -> Value {
    json!({"document_id": {"type": "string"}, "project_root": {"type": "string"},
        "document_kind": kind(), "title": {"type": "string"}, "content": {"type": "string"},
        "path": {"anyOf": [{"type": "string"}, {"type": "null"}]},
        "tags": {"type": "array", "items": {"type": "string"}},
        "references": {"type": "array", "items": reference()}, "metadata": {}})
}

pub(crate) fn input_schema(id: &str) -> Option<Value> {
    if let Some(schema) = super::hooks::input_schema(id) {
        return Some(schema);
    }
    if matches!(id, "resolve_document_reference" | "document.reference") {
        return Some(super::citations::read_input());
    }
    if matches!(id, "resolve_document_space" | "document.space") {
        return Some(object(
            &["purpose"],
            json!({"purpose":{"enum":["self", "current_project"]}}),
        ));
    }
    let required: &[&str] = match id {
        "create_document" | "document.create" => &[
            "document_id",
            "project_root",
            "document_kind",
            "title",
            "content",
        ],
        "get_document" | "document.get" => &["document_id", "project_root"],
        "delete_document" | "document.delete" => &[
            "document_id",
            "project_root",
            "expected_revision",
            "expected_semantic_element_id",
        ],
        "update_document" | "document.update" => &[
            "document_id",
            "project_root",
            "expected_revision",
            "expected_semantic_element_id",
        ],
        "list_documents" | "document.list" => &[],
        "search_documents" | "document.search" => &["query"],
        _ => return None,
    };
    Some(object(required, input_fields(id)))
}

fn input_fields(id: &str) -> Value {
    if matches!(
        id,
        "get_document" | "document.get" | "delete_document" | "document.delete"
    ) {
        let mut properties =
            json!({"document_id": {"type": "string"}, "project_root": {"type": "string"}});
        if matches!(id, "delete_document" | "document.delete") {
            properties["expected_revision"] = json!({"type":"integer", "minimum":1});
            properties["expected_semantic_element_id"] = json!({"type":"string", "minLength":1});
            properties["operation_id"] = json!({"type":"string", "minLength":1});
        }
        return properties;
    }
    if matches!(
        id,
        "list_documents" | "document.list" | "search_documents" | "document.search"
    ) {
        return json!({"project_root": {"type": "string"}, "document_kind": kind(), "query": {"type": "string"}, "include_inactive": {"type": "boolean"}});
    }
    let mut properties = fields();
    properties["operation_id"] = json!({"type":"string", "minLength":1});
    if matches!(id, "update_document" | "document.update") {
        properties
            .as_object_mut()
            .expect("document property object")
            .remove("document_kind");
        properties["expected_revision"] = json!({"type": "integer", "minimum": 0});
        properties["expected_semantic_element_id"] = json!({"type":"string", "minLength":1});
        properties["status"] =
            json!({"type": "string", "enum": ["active", "resolved", "superseded", "archived"]});
        properties["superseded_by"] = json!({"type": "string"});
    }
    properties
}

pub(crate) fn record() -> Value {
    let mut properties = fields();
    properties["access"] = access_schema();
    properties["semantic_element_id"] = json!({"type": "string"});
    properties["attachment_owner_id"] = json!({"type": "string"});
    properties["revision"] = json!({"type": "integer"});
    properties["status"] = json!({"type": "string"});
    for key in [
        "created_at",
        "updated_at",
        "status_changed_at",
        "superseded_by",
        "expires_at",
    ] {
        properties[key] = json!({"type": "string"});
    }
    object(
        &[
            "document_id",
            "semantic_element_id",
            "project_root",
            "document_kind",
            "title",
            "content",
            "references",
            "tags",
            "metadata",
            "status",
            "revision",
        ],
        properties,
    )
}

/// A listed document; the host shortens `content` for agents.
fn listed_record() -> Value {
    let mut schema = record();
    schema["properties"]["content_truncated"] = json!({"type": "boolean"});
    schema["properties"]["content_length"] = json!({"type": "integer"});
    schema
}

fn scored_record() -> Value {
    let mut schema = listed_record();
    schema["properties"]["score"] = json!({"type": "number"});
    schema["required"]
        .as_array_mut()
        .expect("required document fields")
        .push(json!("score"));
    schema
}

pub(crate) fn output_schema(id: &str) -> Option<Value> {
    if let Some(schema) = super::hooks::output_schema(id) {
        return Some(schema);
    }
    match id {
        "resolve_document_reference" | "document.reference" => {
            Some(super::citations::read_output())
        }
        "resolve_document_space" | "document.space" => {
            Some(object(&["space"], json!({"space":space_schema()})))
        }
        "create_document" | "document.create" | "get_document" | "document.get"
        | "update_document" | "document.update" => {
            Some(object(&["document"], json!({"document": record()})))
        }
        "list_documents" | "document.list" => Some(object(
            &["documents", "total"],
            json!({"documents": {"type": "array", "items": listed_record()}, "total": {"type": "integer"}}),
        )),
        "search_documents" | "document.search" => Some(object(
            &["documents", "total", "mode"],
            json!({"documents": {"type": "array", "items": scored_record()}, "total": {"type": "integer"}, "mode": {"type": "string"}}),
        )),
        "delete_document" | "document.delete" => Some(object(
            &["document_id", "deleted"],
            json!({"document_id": {"type": "string"}, "deleted": {"type": "boolean"}}),
        )),
        _ => None,
    }
}
