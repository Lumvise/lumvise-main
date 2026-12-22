//! Global MCP catalog derived from installed compiled exports.
//!
//! Uses `cataloged_plugins` (all installed), not `published_plugins` (ready only),
//! so a stopped or not-yet-started plugin keeps its MCP route and reports temporary
//! unavailability on invocation instead of vanishing from `tools/list`. This contract
//! is covered by `compiled_plugin_restart_keeps_route_and_recovers_invocation`.

use lumvise_plugin_package::ExportSurface;
use lumvise_plugin_protocol::WireOutcome;
use lumvise_plugin_runtime::{
    PluginInvocationClass, PluginInvocationContext,
    PluginInvocationRequest as RuntimeInvocationRequest, PublishedPlugin,
};
use serde_json::json;

use super::{
    PluginEndpoints, PluginInvocationLifecycle, PluginInvocationRequest, PluginInvocationResponse,
    PluginInvocationStatus, PluginMcpTool,
};
use crate::{AppCoreError, Result};

#[derive(Clone)]
pub(crate) struct McpToolRoute {
    pub(crate) plugin_id: String,
    pub(crate) export_id: String,
}

pub(crate) struct McpCatalog {
    tools: Vec<PluginMcpTool>,
}

impl McpCatalog {
    pub(crate) fn load(endpoints: &PluginEndpoints<'_>) -> Result<Self> {
        let candidates = compiled_candidates(endpoints.app.plugin_system().cataloged_plugins()?);
        finalize_catalog(candidates)
    }

    pub(crate) fn into_tools(self) -> Vec<PluginMcpTool> {
        self.tools
    }
}

/// Finds the one export behind a tool name without copying any tool schema.
/// For example, `resolve_route(endpoints, "app_plugin.builtin.semantic.search_graph")`.
pub(crate) fn resolve_route(
    endpoints: &PluginEndpoints<'_>,
    tool_name: &str,
) -> Result<McpToolRoute> {
    let mut plugins = endpoints.app.plugin_system().cataloged_plugins()?;
    plugins.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    let mut matches = plugins.iter().flat_map(|plugin| {
        plugin
            .exports
            .iter()
            .filter(|export| {
                matches!(export.surface, ExportSurface::McpTool)
                    && tool_name_for(&plugin.plugin_id, &export.id) == tool_name
            })
            .map(|export| McpToolRoute {
                plugin_id: plugin.plugin_id.clone(),
                export_id: export.id.clone(),
            })
    });
    let route = matches
        .next()
        .ok_or_else(|| AppCoreError::invalid_value(tool_name, "ready compiled plugin tool"))?;
    if let Some(other) = matches.next() {
        return Err(collision(tool_name, &route.plugin_id, &other.plugin_id));
    }
    Ok(route)
}

fn tool_name_for(plugin_id: &str, export_id: &str) -> String {
    format!("app_plugin.{plugin_id}.{export_id}")
}

pub(crate) fn invoke_compiled(
    endpoints: &PluginEndpoints<'_>,
    plugin_id: &str,
    export_id: &str,
    request: PluginInvocationRequest,
) -> Result<PluginInvocationResponse> {
    let lifecycle = super::invocation::local_invocation_lifecycle("app-core-mcp", None);
    invoke_compiled_controlled(
        endpoints,
        plugin_id,
        export_id,
        request.arguments,
        lifecycle,
    )
}

pub(crate) fn invoke_compiled_controlled(
    endpoints: &PluginEndpoints<'_>,
    plugin_id: &str,
    export_id: &str,
    arguments: serde_json::Value,
    lifecycle: PluginInvocationLifecycle,
) -> Result<PluginInvocationResponse> {
    let context = PluginInvocationContext::new(
        lifecycle.request_id,
        lifecycle.owner_id,
        PluginInvocationClass::Foreground,
        lifecycle.deadline,
    )
    .with_route_identity(lifecycle.session_id, lifecycle.scope_id)
    .with_scope_epoch(lifecycle.scope_epoch);
    let context = lifecycle
        .mcp_origin
        .map_or(context.clone(), |origin| context.with_mcp_origin(origin));
    let request = RuntimeInvocationRequest::new(plugin_id, export_id, arguments, context);
    let outcome = endpoints.app.plugin_system().invoke_controlled(request)?;
    Ok(invocation_response(outcome))
}

fn compiled_candidates(mut plugins: Vec<PublishedPlugin>) -> Vec<PluginMcpTool> {
    plugins.sort_by(|left, right| left.plugin_id.cmp(&right.plugin_id));
    plugins
        .into_iter()
        .flat_map(compiled_plugin_candidates)
        .collect()
}

fn compiled_plugin_candidates(plugin: PublishedPlugin) -> Vec<PluginMcpTool> {
    plugin
        .exports
        .iter()
        .filter(|export| matches!(export.surface, ExportSurface::McpTool))
        .map(|export| {
            let description = if export.description.trim().is_empty() {
                &export.name
            } else {
                &export.description
            };
            candidate(
                &plugin.plugin_id,
                export.id.clone(),
                description.clone(),
                export.input_schema.clone(),
            )
        })
        .collect()
}

fn candidate(
    plugin_id: &str,
    export_id: String,
    description: String,
    input_schema: serde_json::Value,
) -> PluginMcpTool {
    let tool_name = tool_name_for(plugin_id, &export_id);
    PluginMcpTool {
        plugin_id: plugin_id.into(),
        tool_name,
        description,
        input_schema,
    }
}

fn finalize_catalog(mut tools: Vec<PluginMcpTool>) -> Result<McpCatalog> {
    tools.sort_by(|left, right| left.tool_name.cmp(&right.tool_name));
    reject_collisions(&tools)?;
    Ok(McpCatalog { tools })
}

fn collision(tool_name: &str, left: &str, right: &str) -> AppCoreError {
    AppCoreError::PluginMcpCollision {
        tool_name: tool_name.into(),
        plugin_ids: vec![left.into(), right.into()],
    }
}

fn reject_collisions(tools: &[PluginMcpTool]) -> Result<()> {
    for pair in tools.windows(2) {
        if pair[0].tool_name != pair[1].tool_name {
            continue;
        }
        return Err(collision(
            &pair[0].tool_name,
            &pair[0].plugin_id,
            &pair[1].plugin_id,
        ));
    }
    Ok(())
}

fn invocation_response(outcome: WireOutcome) -> PluginInvocationResponse {
    match outcome {
        WireOutcome::Succeeded { value } => PluginInvocationResponse {
            status: PluginInvocationStatus::Completed,
            output: value,
            job_id: None,
        },
        WireOutcome::Failed { error } => PluginInvocationResponse {
            status: PluginInvocationStatus::Failed,
            output: json!({"error": {"code": error.code, "message": error.message,
                "details": error.details, "retryable": error.retryable}}),
            job_id: None,
        },
    }
}
