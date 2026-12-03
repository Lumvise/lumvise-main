//! Knowledge owns these scoped graph reads; Semantic owns traversal and presentation.
//! Call through Knowledge exports; normalization and `invoke_public` remain internal.
use lumvise_contracts::RelationshipTreeRequestV2;
use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

const CAPABILITY: &str = "plugin.invoke";
const SEMANTIC_PLUGIN_ID: &str = "builtin.semantic";
pub(crate) const KNOWLEDGE_TREE_FIELDS: [&str; 7] = [
    "project_root",
    "semantic_element_id",
    "total_nodes",
    "max_depth",
    "roots",
    "commit_version",
    "published_at",
];

#[derive(Deserialize, Serialize)]
struct SemanticTreeInput {
    project_root: Option<String>,
    semantic_element_id: Option<String>,
    max_depth: Option<usize>,
    include_inactive: Option<bool>,
}

#[derive(Deserialize, Serialize)]
struct SemanticSearchInput {
    query: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    project_root: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    element_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_inactive: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    limit: Option<u64>,
}

pub(crate) fn search_elements(
    context: &mut PluginContext<'_>,
    input: Value,
) -> Result<Value, PluginError> {
    let semantic_input = normalized_input::<SemanticSearchInput>(input)?;
    let output = invoke_public(context, "search_semantic_elements", semantic_input)?;
    let elements = output["results"]
        .as_array()
        .ok_or_else(|| invalid_output("search_semantic_elements", &output))?
        .iter()
        .filter_map(|result| result.get("element").cloned())
        .collect::<Vec<_>>();
    Ok(json!({"elements": elements, "mode": output["mode"]}))
}

pub(crate) fn get_tree(
    context: &mut PluginContext<'_>,
    input: Value,
) -> Result<Value, PluginError> {
    let semantic_input = normalized_input::<SemanticTreeInput>(input)?;
    let mut output = invoke_public(context, "get_semantic_tree", semantic_input)?;
    // Semantic may add fields beyond Knowledge's signed response; keep its values unchanged.
    if let Some(tree) = output.as_object_mut() {
        tree.retain(|field, _| KNOWLEDGE_TREE_FIELDS.contains(&field.as_str()));
    }
    Ok(output)
}

pub(crate) fn get_dependencies(
    context: &mut PluginContext<'_>,
    input: Value,
) -> Result<Value, PluginError> {
    let semantic_input = normalized_input::<RelationshipTreeRequestV2>(input)?;
    invoke_public(context, "get_dependency_tree", semantic_input)
}

fn normalized_input<Request: DeserializeOwned + Serialize>(
    input: Value,
) -> Result<Value, PluginError> {
    let request: Request = serde_json::from_value(input.clone()).map_err(|error| {
        PluginError::new(
            "invalid_input",
            format!("invalid Knowledge semantic input `{input}`; expected public Semantic request fields: {error}"),
            false,
        )
    })?;
    serde_json::to_value(request).map_err(|error| {
        PluginError::new(
            "invalid_input",
            format!("Knowledge semantic normalization of `{input}` failed; expected serializable public fields: {error}"),
            false,
        )
    })
}

pub(crate) fn invoke_public(
    context: &mut PluginContext<'_>,
    export_id: &str,
    input: Value,
) -> Result<Value, PluginError> {
    let output = context.host_call(
        CAPABILITY,
        json!({"plugin_id": SEMANTIC_PLUGIN_ID, "export_id": export_id, "input": input}),
    )?;
    output
        .get("output")
        .cloned()
        .ok_or_else(|| invalid_output(export_id, &output))
}

fn invalid_output(export_id: &str, output: &Value) -> PluginError {
    PluginError::new(
        "invalid_plugin_invoke_response",
        format!(
            "invalid plugin.invoke response `{output}` for `{SEMANTIC_PLUGIN_ID}/{export_id}`; expected object field `output`"
        ),
        false,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_identity_is_consumed_before_semantic_plugin_invocation() {
        let normalized = normalized_input::<SemanticSearchInput>(json!({
            "query":"architecture", "project_root":"/project",
            "plugin_id":"builtin.assistant", "session_id":"session-7"
        }))
        .expect("normalize scoped semantic search");

        assert_eq!(
            normalized,
            json!({"query":"architecture", "project_root":"/project"})
        );
    }
}
