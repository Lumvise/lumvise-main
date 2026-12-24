//! Project sharing derives from the host registry, never a model-provided root.
use super::*;
use lumvise_contracts::KNOWLEDGE_MCP_SCOPE;
use sha2::{Digest, Sha256};
use std::time::Instant;

impl KnowledgeAuthority {
    /// Lets one direct call of an Agents tool act with exactly the rights of the proven connector
    /// that made it. Without this step an Agents frame has only the scope of a bound Agent.
    pub(super) fn bind_caller(
        &self,
        plugin: &str,
        context: &PluginInvocationContext,
    ) -> Result<(), HostCapabilityError> {
        let [frame] = context.plugin_chain() else {
            return Err(unbound(context));
        };
        let origin = context.mcp_origin().ok_or_else(|| unbound(context))?;
        if plugin != AGENTS
            || frame.plugin_id != AGENTS
            || context.scope_id() != Some(KNOWLEDGE_MCP_SCOPE)
            || context.session_id() != Some(origin.connection_id.as_str())
            || origin.connector_id.is_none()
            || self.has_agent_binding(frame.binding_id, context)?
        {
            return Err(unbound(context));
        }
        self.mcp_membership
            .require_connector(&origin.connection_id, origin.connector_id.as_deref())
            .map_err(|error| invalid(&json!(origin.connection_id), &error))?;
        let mut callers = self.caller_bindings.lock().map_err(|_| unbound(context))?;
        callers.retain(|_, deadline| *deadline > Instant::now());
        callers.insert(frame.binding_id, context.deadline());
        Ok(())
    }

    pub(super) fn acts_as_caller(
        &self,
        frame: u64,
        context: &PluginInvocationContext,
    ) -> Result<bool, HostCapabilityError> {
        let callers = self.caller_bindings.lock().map_err(|_| unbound(context))?;
        Ok(callers
            .get(&frame)
            .is_some_and(|deadline| *deadline > Instant::now())
            && context.scope_id() == Some(KNOWLEDGE_MCP_SCOPE))
    }

    pub(super) fn current_mcp(
        &self,
        semantic: &dyn SemanticPersistence,
        context: &PluginInvocationContext,
        control: &InvocationControl,
    ) -> Result<KnowledgeAccessContext, HostCapabilityError> {
        let connection = context.session_id().ok_or_else(|| unbound(context))?;
        let binding = self
            .mcp_membership
            .scope(connection, context.scope_epoch())
            .map_err(|error| self.mcp_scope_denial(context, connection, &error))?;
        let authority = self.identity(control)?;
        let grant = resolve_grant(semantic, &binding.project_root, &authority, control)?;
        let project = grant.project.clone();
        if project.project_id != binding.project_id
            || project.storage_authority
                != binding.storage_authority.as_deref().unwrap_or(&authority)
        {
            return Err(invalid(
                &json!(binding.project_root),
                "current authorized project with the captured lineage",
            ));
        }
        self.mcp_membership
            .scope(connection, context.scope_epoch())
            .map_err(|error| invalid(&json!(connection), &error))?;
        Ok(mcp_access(authority, project, grant))
    }

    fn mcp_scope_denial(
        &self,
        context: &PluginInvocationContext,
        connection: &str,
        expected: &str,
    ) -> HostCapabilityError {
        if context.scope_epoch().is_none()
            && self
                .mcp_membership
                .roots()
                .is_ok_and(|roots| roots.get(connection) == Some(&None))
        {
            return HostCapabilityError::new(
                CAPABILITY,
                "knowledge_scope_denied",
                "no project is bound; call set_current_project first",
                false,
            );
        }
        invalid(&json!(connection), expected)
    }
}

fn mcp_access(
    authority: String,
    project: KnowledgeProjectIdentity,
    grant: KnowledgeProjectGrant,
) -> KnowledgeAccessContext {
    KnowledgeAccessContext {
        principal_kind: KnowledgePrincipalKind::Mcp,
        principal_id: project.project_id.clone(),
        space: Some(mcp_space(&authority, &project)),
        security_domain: authority.clone(),
        storage_authority: authority,
        project_grants: vec![grant],
        active_project: Some(project.clone()),
        source_projects: vec![project],
    }
}

pub(super) fn mcp_space(
    authority: &str,
    project: &KnowledgeProjectIdentity,
) -> KnowledgeSpaceDescriptor {
    let domain = format!(
        "{:x}",
        Sha256::digest(
            serde_json::to_vec(&(&project.storage_authority, &project.project_id))
                .expect("project identity serializes")
        )
    );
    KnowledgeSpaceDescriptor {
        space_id: format!("mcp:{authority}:{domain}"),
        space_kind: KnowledgeSpaceKind::McpProject,
        project_root: format!("mcp-space://{authority}/{domain}"),
        principal_id: project.project_id.clone(),
        security_domain: authority.into(),
        storage_authority: authority.into(),
        shared_project: Some(project.clone()),
        revision: 1,
    }
}
