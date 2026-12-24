//! Shortens Knowledge document lists for agents, whose context a single long report can fill.
//! App screens and other plugins call the same exports on other paths and receive complete documents.
use serde_json::{Value, json};

const EXCERPT_CHARS: usize = 1_000;

/// Cuts each long `content` of a document list or search and marks it as cut.
/// Example: `shorten("builtin.knowledge", "list_documents", &mut output)`.
pub(super) fn shorten(plugin_id: &str, export_id: &str, output: &mut Value) {
    if plugin_id != "builtin.knowledge"
        || !matches!(
            export_id,
            "list_documents" | "document.list" | "search_documents" | "document.search"
        )
    {
        return;
    }
    let documents = output.get_mut("documents").and_then(Value::as_array_mut);
    for document in documents.into_iter().flatten() {
        let Some(content) = document["content"].as_str() else {
            continue;
        };
        let Some((end, _)) = content.char_indices().nth(EXCERPT_CHARS) else {
            continue;
        };
        let (excerpt, length) = (content[..end].to_owned(), content.chars().count());
        document["content"] = json!(excerpt);
        document["content_truncated"] = json!(true);
        document["content_length"] = json!(length);
    }
}
