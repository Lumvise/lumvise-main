//! Ready-only discovery and surface-checked invocation for signed Commands.

use super::PluginSystem;
use crate::{ExportDescriptor, PluginInvocationContext, PluginRuntimeError};
use lumvise_plugin_package::ExportSurface;

/// One ready compiled Command declared by signed package metadata.
#[derive(Clone, Debug)]
pub struct PublishedCommand {
    /// Stable signed plugin identity.
    pub plugin_id: String,
    /// Full signed Command descriptor, including its schemas.
    pub export: ExportDescriptor,
}

pub(super) fn require_command_origin(
    plugin_id: &str,
    export_id: &str,
    context: &PluginInvocationContext,
) -> Result<(), PluginRuntimeError> {
    if (plugin_id, export_id) != ("builtin.agents", "approve_mission") {
        return Ok(());
    }
    // A nested caller may inherit the desktop interaction that started its parent.
    if context.is_human_interaction()
        && context.plugin_chain().is_empty()
        && context.mcp_origin().is_none()
        && context.scope_id().is_none()
    {
        return Ok(());
    }
    Err(PluginRuntimeError::InvocationContextInvalid {
        field: "mission approval origin",
        value: context.owner_id().to_owned(),
        expected: "a direct human command from the desktop",
    })
}

impl PluginSystem {
    /// Returns signed Commands from ready plugin processes only.
    ///
    /// # Errors
    /// Returns [`PluginRuntimeError::CatalogPoisoned`] when catalog state is unavailable.
    pub fn command_exports(&self) -> Result<Vec<PublishedCommand>, PluginRuntimeError> {
        let mut commands = self
            .published_plugins()?
            .into_iter()
            .flat_map(commands_for_plugin)
            .collect::<Vec<_>>();
        commands.sort_by(|left, right| {
            left.plugin_id
                .cmp(&right.plugin_id)
                .then_with(|| left.export.id.cmp(&right.export.id))
        });
        Ok(commands)
    }
}

fn commands_for_plugin(plugin: super::PublishedPlugin) -> Vec<PublishedCommand> {
    plugin
        .exports
        .iter()
        .filter(|export| export.surface == ExportSurface::Command)
        .map(|export| PublishedCommand {
            plugin_id: plugin.plugin_id.clone(),
            export: export.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{PluginInvocationClass, PluginMcpOrigin};
    use std::time::Instant;

    #[test]
    fn inherited_human_interaction_cannot_approve_missions_from_another_origin() {
        let human = PluginInvocationContext::new(
            "approval",
            "desktop-renderer-command",
            PluginInvocationClass::Foreground,
            Instant::now(),
        )
        .with_human_interaction();
        let inherited = [
            human
                .clone()
                .enter_plugin("builtin.assistant", "start_assistant_session"),
            human
                .clone()
                .with_mcp_origin(PluginMcpOrigin::unidentified("connector-1")),
            human.with_route_identity("session-1", Some("scope-1".into())),
        ];
        for context in inherited {
            assert!(matches!(
                require_command_origin("builtin.agents", "approve_mission", &context),
                Err(PluginRuntimeError::InvocationContextInvalid {
                    field: "mission approval origin",
                    ..
                })
            ));
        }
    }
}
