use lumvise_app_core::AppRuntimeCoordinator;
use lumvise_app_core::RuntimeConnection;
use lumvise_app_core::RuntimeCoordinatorError;
use lumvise_mcp_core::app_bridge_transport::{
    AppBridgeHttpMethod, AppBridgeHttpTransport, AppBridgeRequestError,
};
use lumvise_mcp_core::{
    APP_BRIDGE_PROTOCOL_MAJOR, AppBridgeCancellationRequestV3, AppBridgeCancellationResponseV3,
    AppBridgeInvocationRequestV3, AppBridgeInvocationResponseV3, AppBridgeInvocationStatusV3,
    McpInvocationContext,
};
use prost::Message;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

const RUNTIME_DISCOVERY_FILE: &str = "runtime.json";
/// Discovery must stay responsive; a slow request list only degrades the notice.
const CONNECTOR_REQUEST_DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
mod startup_connection;
use startup_connection::StartupConnection;
#[cfg(test)]
mod discovery_tests;
#[cfg(test)]
mod startup_tests;
#[derive(Clone)]
pub struct AppBridgeConfig {
    pub(crate) connector_credential: Option<lumvise_contracts::ConnectorCredential>,
    pub(crate) connector_display_name: Option<String>,
    discovery_path: PathBuf,
    coordinator: Arc<AppRuntimeCoordinator>,
}

impl std::fmt::Debug for AppBridgeConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AppBridgeConfig")
            .field("discovery_path", &self.discovery_path)
            .finish()
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
struct PluginCapability {
    plugin_id: String,
    capability_id: String,
    dynamic_tool_name: Option<String>,
    input_schema: Option<Value>,
    description: Option<String>,
    #[serde(default)]
    availability: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct PluginSurface {
    generation: String,
    #[serde(default = "current_freshness")]
    freshness: String,
    #[serde(default)]
    capabilities: Vec<PluginCapability>,
}

fn current_freshness() -> String {
    "current".into()
}

#[derive(Clone)]
struct ActiveTarget {
    plugin_id: String,
    connection: RuntimeConnection,
    owner_id: String,
    session_id: String,
    scope_id: Option<String>,
    scope_epoch: Option<u64>,
    interrupt_on_cancel: bool,
}

pub(crate) struct AppBridgeRuntime {
    config: AppBridgeConfig,
    project_connection_id: Option<String>,
    startup: StartupConnection,
    transport: AppBridgeHttpTransport,
    active_targets: Mutex<HashMap<(String, String), ActiveTarget>>,
    next_interrupt_request: AtomicU64,
    last_known_surface: Mutex<Option<PluginSurface>>,
}

impl AppBridgeConfig {
    /// Uses the canonical app-daemon discovery marker.
    ///
    /// # Example
    ///
    /// ```
    /// let config = lumvise_mcp_app_adapter::AppBridgeConfig::discovery();
    pub fn discovery() -> Self {
        let root = AppRuntimeCoordinator::production()
            .runtime_root()
            .to_path_buf();
        Self {
            connector_credential: None,
            connector_display_name: None,
            discovery_path: root.join(RUNTIME_DISCOVERY_FILE),
            coordinator: Arc::new(coordinator_for(root)),
        }
    }

    /// Overrides the app-daemon discovery marker path.
    ///
    /// # Example
    ///
    /// ```
    /// let _config = lumvise_mcp_app_adapter::AppBridgeConfig::discovery()
    ///     .with_discovery_path("/tmp/lumvise-runtime.json");
    /// ```
    pub fn with_discovery_path(mut self, path: impl AsRef<Path>) -> Self {
        self.discovery_path = path.as_ref().to_path_buf();
        self.coordinator = Arc::new(coordinator_for(self.runtime_root()));
        self
    }

    /// Overrides the private runtime root for tests and isolated harnesses.
    pub fn with_runtime_root(mut self, root: impl AsRef<Path>) -> Self {
        let root = root.as_ref().to_path_buf();
        self.discovery_path = root.join(RUNTIME_DISCOVERY_FILE);
        self.coordinator = Arc::new(coordinator_for(root));
        self
    }

    /// Associates this configured installation with its private proof, not a process ID.
    /// Example: load a protected credential file during connector setup, then set its label.
    pub fn with_connector_credential(
        mut self,
        credential: lumvise_contracts::ConnectorCredential,
        display_name: impl Into<String>,
    ) -> Self {
        self.connector_credential = Some(credential);
        self.connector_display_name = Some(display_name.into());
        self
    }

    pub(crate) fn coordinator(&self) -> &AppRuntimeCoordinator {
        self.coordinator.as_ref()
    }

    #[cfg(test)]
    pub(crate) fn is_terminal(&self) -> bool {
        matches!(
            self.probe_ready_generation(),
            Err(RuntimeCoordinatorError::Quitting)
        )
    }

    pub(crate) fn runtime_root(&self) -> PathBuf {
        self.discovery_path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub(crate) fn current_connection(&self) -> std::result::Result<RuntimeConnection, String> {
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        self.current_connection_until(
            std::time::Instant::now() + std::time::Duration::from_secs(60),
            &cancelled,
        )
    }

    /// Resolves a generation within the caller's deadline, preserving explicit-quit fencing.
    /// Example: `config.current_connection_until(deadline, cancelled)?` before dispatch.
    pub(crate) fn current_connection_until(
        &self,
        deadline: std::time::Instant,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> std::result::Result<RuntimeConnection, String> {
        match self.probe_ready_generation() {
            Ok(Some(connection)) => Ok(connection),
            Ok(None) => self.connect_background_generation(deadline, cancelled),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Checks authenticated readiness through the shared generation owner without launching.
    /// Example: `config.probe_ready_generation()?` during optional discovery.
    pub(crate) fn probe_ready_generation(
        &self,
    ) -> Result<Option<RuntimeConnection>, RuntimeCoordinatorError> {
        self.coordinator().try_ready_connection()
    }

    fn connect_background_generation(
        &self,
        deadline: std::time::Instant,
        cancelled: &AtomicBool,
    ) -> Result<RuntimeConnection, String> {
        self.coordinator()
            .ensure_ready(
                lumvise_app_core::ActivationRequest {
                    background: true,
                    ..Default::default()
                },
                deadline,
                cancelled,
            )
            .map_err(|error| error.to_string())
    }
}

impl AppBridgeRuntime {
    pub(crate) fn with_project_connection(mut self, connection: &str) -> Self {
        self.project_connection_id = Some(connection.to_owned());
        self
    }

    pub(crate) fn start(config: AppBridgeConfig) -> Self {
        Self {
            project_connection_id: None,
            startup: StartupConnection::new(config.clone()),
            config,
            transport: AppBridgeHttpTransport::new(),
            active_targets: Mutex::new(HashMap::new()),
            next_interrupt_request: AtomicU64::new(1),
            last_known_surface: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub(crate) fn cached_catalog_fixture(root: &Path, catalog: Value) -> Self {
        let config = AppBridgeConfig {
            connector_credential: None,
            connector_display_name: None,
            discovery_path: root.join(RUNTIME_DISCOVERY_FILE),
            coordinator: Arc::new(AppRuntimeCoordinator::new(root, FakeCatalogOnlyLauncher)),
        };
        let runtime = Self::start(config);
        *runtime.last_known_surface.lock().unwrap() =
            Some(serde_json::from_value(catalog).unwrap());
        runtime
    }

    pub(crate) fn status(&self) -> Value {
        let (connection, error) = match self.startup.probe() {
            Ok(connection) => (connection, None),
            Err(error) => (None, Some(error)),
        };
        json!({
            "linked": connection.is_some(),
            "state": if connection.is_some() { "ready" } else if error.is_some() { "unavailable" } else { "initializing" },
            "error": error,
            "base_url": connection.map(|value| value.app_bridge_base_url),
        })
    }

    pub(crate) fn discover_plugins(&self) -> std::result::Result<Value, String> {
        match self.refresh_surface() {
            Ok(surface) => serde_json::to_value(surface).map_err(|error| error.to_string()),
            Err(error) => self.stale_surface(error),
        }
    }

    pub(crate) fn invoke_dynamic_tool_controlled(
        &self,
        context: &McpInvocationContext,
        tool_name: &str,
        arguments: Value,
    ) -> std::result::Result<AppBridgeInvocationResponseV3, String> {
        let capability = self.capability_for_tool(tool_name)?;
        self.invoke_controlled(context, &capability, invocation_input(arguments))
    }

    pub(crate) fn invoke_capability_controlled(
        &self,
        context: &McpInvocationContext,
        arguments: Value,
    ) -> std::result::Result<AppBridgeInvocationResponseV3, String> {
        let (capability, input) = direct_capability(arguments)?;
        self.invoke_controlled(context, &capability, input)
    }

    /// Only an authenticated connector identity can own Assistant requests.
    pub(crate) fn has_connector_identity(&self) -> bool {
        self.config.connector_credential.is_some()
    }

    /// Lists open Assistant requests for the connector that owns this MCP connection.
    pub(crate) fn invoke_connector_requests_controlled(
        &self,
        context: &McpInvocationContext,
    ) -> std::result::Result<AppBridgeInvocationResponseV3, String> {
        let capability = PluginCapability {
            plugin_id: "builtin.assistant".into(),
            capability_id: "list_connector_requests".into(),
            dynamic_tool_name: None,
            input_schema: None,
            availability: None,
            description: None,
        };
        let bounded = McpInvocationContext::with_timeout(
            context.request_id(),
            context.owner_id(),
            context.session_id(),
            context.scope_id().map(str::to_owned),
            CONNECTOR_REQUEST_DISCOVERY_TIMEOUT,
        );
        self.invoke_controlled(&bounded, &capability, json!({}))
    }

    pub(crate) fn invoke_scoped_tool_controlled(
        &self,
        context: &McpInvocationContext,
        plugin_id: &str,
        capability_id: &str,
        session_id: &str,
        scope_id: &str,
        scope_epoch: u64,
        input: Value,
        interrupt_on_cancel: bool,
        timeout: std::time::Duration,
    ) -> std::result::Result<AppBridgeInvocationResponseV3, String> {
        let deadline = std::time::SystemTime::now()
            .checked_add(timeout.min(context.remaining()))
            .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|value| value.as_millis().try_into().unwrap_or(u64::MAX))
            .unwrap_or_else(|| context.deadline_unix_ms());
        let wire_context = McpInvocationContext::new(
            context.request_id(),
            "builtin.assistant",
            session_id,
            Some(scope_id.to_owned()),
            deadline,
        );
        self.invoke_controlled_with_identity(
            context,
            &wire_context,
            &PluginCapability {
                plugin_id: plugin_id.to_owned(),
                capability_id: capability_id.to_owned(),
                dynamic_tool_name: None,
                input_schema: None,
                availability: None,
                description: None,
            },
            input,
            Some(scope_epoch),
            interrupt_on_cancel,
        )
    }

    pub(crate) fn cancel_controlled(
        &self,
        context: &McpInvocationContext,
    ) -> std::result::Result<bool, String> {
        let Some(target) = self.active_target(context)? else {
            return Ok(false);
        };
        let request = AppBridgeCancellationRequestV3 {
            protocol_major: APP_BRIDGE_PROTOCOL_MAJOR,
            connector_credential: self
                .config
                .connector_credential
                .as_ref()
                .map(|proof| proof.0.clone()),
            connector_connection_id: self.project_connection_id.clone(),
            request_id: context.request_id().to_owned(),
            owner_id: target.owner_id.clone(),
            session_id: target.session_id.clone(),
            scope_id: target.scope_id.clone(),
            plugin_id: target.plugin_id.clone(),
        };
        let cancelled = self
            .post_protobuf(
                &target.connection,
                "/api/mcp/plugins/cancel-v3",
                request.encode_to_vec(),
            )
            .and_then(|response| {
                let response = AppBridgeCancellationResponseV3::decode(response.as_slice())
                    .map_err(|error| {
                        format!("invalid app bridge cancellation response: {error}")
                    })?;
                require_protocol(response.protocol_major)?;
                Ok(response.cancelled)
            });
        self.remove_target(context);
        let interrupted = target
            .interrupt_on_cancel
            .then(|| self.interrupt_assistant_session(context, &target))
            .transpose()
            .map(|_| ());
        match (cancelled, interrupted) {
            (Ok(cancelled), Ok(())) => Ok(cancelled),
            (Err(error), Ok(())) | (Ok(_), Err(error)) => Err(error),
            (Err(cancel_error), Err(interrupt_error)) => Err(format!(
                "{cancel_error}; terminal Assistant interruption also failed: {interrupt_error}"
            )),
        }
    }

    fn interrupt_assistant_session(
        &self,
        context: &McpInvocationContext,
        target: &ActiveTarget,
    ) -> std::result::Result<(), String> {
        let sequence = self.next_interrupt_request.fetch_add(1, Ordering::Relaxed);
        let request = AppBridgeInvocationRequestV3 {
            protocol_major: APP_BRIDGE_PROTOCOL_MAJOR,
            connector_credential: self
                .config
                .connector_credential
                .as_ref()
                .map(|proof| proof.0.clone()),
            connector_connection_id: self.project_connection_id.clone(),
            request_id: format!("{}:interrupted:{sequence}", context.request_id()),
            owner_id: context.owner_id().to_owned(),
            session_id: target.session_id.clone(),
            scope_id: None,
            scope_epoch: None,
            deadline_unix_ms: context.deadline_unix_ms(),
            plugin_id: "builtin.assistant".into(),
            capability_id: "advance_assistant_state".into(),
            input_json: serde_json::to_vec(&json!({
                "session_id": target.session_id.clone(),
                "session_epoch": target.scope_epoch,
                "event": "interrupted",
                "error": "MCP caller cancelled the active Assistant turn"
            }))
            .map_err(|error| error.to_string())?,
        };
        let response = self.post_protobuf_with_timeout(
            &target.connection,
            "/api/mcp/plugins/invoke-v3",
            request.encode_to_vec(),
            context.remaining(),
        )?;
        let response = AppBridgeInvocationResponseV3::decode(response.as_slice())
            .map_err(|error| format!("invalid app bridge interruption response: {error}"))?;
        require_protocol(response.protocol_major)?;
        if AppBridgeInvocationStatusV3::try_from(response.status)
            .unwrap_or(AppBridgeInvocationStatusV3::Internal)
            != AppBridgeInvocationStatusV3::Completed
        {
            return Err(format!(
                "terminal Assistant interruption failed: {}",
                response.message
            ));
        }
        Ok(())
    }

    pub(crate) fn plugin_tools(&self) -> std::result::Result<Vec<Value>, String> {
        // MCP must initialize even before the database-backed app catalog exists.
        // Discovery reports the error; the base status/invocation tools stay usable.
        let surface = self.refresh_surface().ok().or(self.cached_surface()?);
        Ok(surface
            .into_iter()
            .flat_map(|surface| surface.capabilities)
            .map(bridge_tool)
            .collect())
    }
    pub(crate) fn scoped_plugin_tools(
        &self,
        scope_id: &str,
    ) -> std::result::Result<Vec<Value>, String> {
        Ok(self
            .scoped_plugin_surface(scope_id)?
            .capabilities
            .into_iter()
            .map(bridge_tool)
            .collect())
    }

    pub(crate) fn scoped_tool_owner(
        &self,
        scope_id: &str,
        name: &str,
        requested_plugin: Option<&str>,
    ) -> std::result::Result<Option<(String, String)>, String> {
        Ok(self
            .scoped_plugin_surface(scope_id)?
            .capabilities
            .into_iter()
            .find(|capability| {
                requested_plugin.is_none_or(|plugin| plugin == capability.plugin_id)
                    && (capability_tool_name(capability) == name
                        || capability.capability_id == name)
                    && capability
                        .availability
                        .as_deref()
                        .is_none_or(|state| state == "ready")
            })
            .map(|capability| (capability.plugin_id, capability.capability_id)))
    }

    fn scoped_plugin_surface(&self, scope_id: &str) -> std::result::Result<PluginSurface, String> {
        if scope_id.is_empty()
            || !scope_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        {
            return Err(format!(
                "invalid scope_id {scope_id:?}; expected non-empty ASCII identifier"
            ));
        }
        let surface = self.get_json(&format!(
            "/api/mcp/plugins/scoped-surface?scope_id={scope_id}"
        ))?;
        let label = surface.to_string();
        let surface = serde_json::from_value::<PluginSurface>(surface).map_err(|error| {
            format!(
                "invalid scoped app plugin surface {label}; expected versioned catalog: {error}"
            )
        })?;
        Ok(surface)
    }

    fn capability_for_tool(
        &self,
        tool_name: &str,
    ) -> std::result::Result<PluginCapability, String> {
        let surface = match self.cached_surface()? {
            Some(surface) => surface,
            None => self.refresh_surface()?,
        };
        surface
            .capabilities
            .into_iter()
            .find(|capability| capability_tool_name(capability) == tool_name)
            .ok_or_else(|| {
                format!("missing app tool {tool_name:?}; expected advertised capability")
            })
    }

    fn refresh_surface(&self) -> std::result::Result<PluginSurface, String> {
        let value = self.get_json("/api/mcp/plugins/surface")?;
        let label = value.to_string();
        let surface = serde_json::from_value::<PluginSurface>(value).map_err(|error| {
            format!("invalid app plugin surface {label}; expected versioned catalog: {error}")
        })?;
        *self
            .last_known_surface
            .lock()
            .map_err(|_| "app bridge catalog cache lock is poisoned".to_string())? =
            Some(surface.clone());
        Ok(surface)
    }

    fn cached_surface(&self) -> std::result::Result<Option<PluginSurface>, String> {
        Ok(self
            .last_known_surface
            .lock()
            .map_err(|_| "app bridge catalog cache lock is poisoned".to_string())?
            .clone())
    }

    fn stale_surface(&self, error: String) -> std::result::Result<Value, String> {
        let Some(mut surface) = self.cached_surface()? else {
            return Err(error);
        };
        surface.freshness = "stale".into();
        let mut value = serde_json::to_value(surface).map_err(|error| error.to_string())?;
        value["catalog_error"] = Value::String(error);
        Ok(value)
    }

    fn invoke_controlled(
        &self,
        context: &McpInvocationContext,
        capability: &PluginCapability,
        input: Value,
    ) -> std::result::Result<AppBridgeInvocationResponseV3, String> {
        let Some(connection) = &self.project_connection_id else {
            return self
                .invoke_controlled_with_identity(context, context, capability, input, None, false);
        };
        let wire_context = McpInvocationContext::new(
            context.request_id(),
            context.owner_id(),
            connection,
            Some(lumvise_contracts::KNOWLEDGE_MCP_SCOPE.into()),
            context.deadline_unix_ms(),
        );
        self.invoke_controlled_with_identity(context, &wire_context, capability, input, None, false)
    }

    fn invoke_controlled_with_identity(
        &self,
        active_context: &McpInvocationContext,
        wire_context: &McpInvocationContext,
        capability: &PluginCapability,
        input: Value,
        scope_epoch: Option<u64>,
        interrupt_on_cancel: bool,
    ) -> std::result::Result<AppBridgeInvocationResponseV3, String> {
        let cancellation = active_context.cancellation();
        let connection = self.config.current_connection_until(
            std::time::Instant::now() + wire_context.remaining(),
            cancellation.as_atomic(),
        )?;
        let request = AppBridgeInvocationRequestV3 {
            protocol_major: APP_BRIDGE_PROTOCOL_MAJOR,
            connector_credential: self
                .config
                .connector_credential
                .as_ref()
                .map(|proof| proof.0.clone()),
            connector_connection_id: self.project_connection_id.clone(),
            request_id: wire_context.request_id().to_owned(),
            owner_id: wire_context.owner_id().to_owned(),
            session_id: wire_context.session_id().to_owned(),
            scope_id: wire_context.scope_id().map(str::to_owned),
            scope_epoch,
            deadline_unix_ms: wire_context.deadline_unix_ms(),
            plugin_id: capability.plugin_id.clone(),
            capability_id: capability.capability_id.clone(),
            input_json: serde_json::to_vec(&input).map_err(|error| error.to_string())?,
        };
        self.register_target(
            active_context,
            capability,
            wire_context,
            connection.clone(),
            scope_epoch,
            interrupt_on_cancel,
        )?;
        let result = self.post_protobuf_with_timeout(
            &connection,
            "/api/mcp/plugins/invoke-v3",
            request.encode_to_vec(),
            active_context.remaining(),
        );
        self.remove_target(active_context);
        let response = result?;
        let response = AppBridgeInvocationResponseV3::decode(response.as_slice())
            .map_err(|error| format!("invalid app bridge invocation response: {error}"))?;
        require_protocol(response.protocol_major)?;
        Ok(response)
    }

    fn register_target(
        &self,
        active_context: &McpInvocationContext,
        capability: &PluginCapability,
        wire_context: &McpInvocationContext,
        connection: RuntimeConnection,
        scope_epoch: Option<u64>,
        interrupt_on_cancel: bool,
    ) -> std::result::Result<(), String> {
        self.active_targets
            .lock()
            .map_err(|_| "app bridge active target lock is poisoned".to_string())?
            .insert(
                context_key(active_context),
                ActiveTarget {
                    plugin_id: capability.plugin_id.clone(),
                    connection,
                    owner_id: wire_context.owner_id().to_owned(),
                    session_id: wire_context.session_id().to_owned(),
                    scope_id: wire_context.scope_id().map(str::to_owned),
                    scope_epoch,
                    interrupt_on_cancel,
                },
            );
        Ok(())
    }

    fn remove_target(&self, context: &McpInvocationContext) {
        if let Ok(mut targets) = self.active_targets.lock() {
            targets.remove(&context_key(context));
        }
    }

    fn active_target(
        &self,
        context: &McpInvocationContext,
    ) -> std::result::Result<Option<ActiveTarget>, String> {
        Ok(self
            .active_targets
            .lock()
            .map_err(|_| "app bridge active target lock is poisoned".to_string())?
            .get(&context_key(context))
            .cloned())
    }

    fn get_json(&self, path: &str) -> std::result::Result<Value, String> {
        let connection = self.discovery_connection()?;
        self.request_json_safe(&connection, AppBridgeHttpMethod::Get, path, Value::Null)
    }

    fn discovery_connection(&self) -> Result<RuntimeConnection, String> {
        self.startup.probe()?.ok_or_else(|| {
            "app is initializing; expected a ready app bridge before plugin discovery".into()
        })
    }

    fn post_protobuf(
        &self,
        connection: &RuntimeConnection,
        path: &str,
        body: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, String> {
        let path = credentialed_path(connection, path);
        self.transport
            .post_protobuf(&connection.app_bridge_base_url, &path, &body)
            .map_err(|error| error.to_string())
    }

    fn post_protobuf_with_timeout(
        &self,
        connection: &RuntimeConnection,
        path: &str,
        body: Vec<u8>,
        timeout: std::time::Duration,
    ) -> std::result::Result<Vec<u8>, String> {
        let path = credentialed_path(connection, path);
        self.transport
            .post_protobuf_with_timeout(&connection.app_bridge_base_url, &path, &body, timeout)
            .map_err(|error| error.to_string())
    }

    fn request_json_safe(
        &self,
        connection: &RuntimeConnection,
        method: AppBridgeHttpMethod,
        path: &str,
        body: Value,
    ) -> std::result::Result<Value, String> {
        let request_path = credentialed_path(connection, path);
        match self.transport.request_json(
            &connection.app_bridge_base_url,
            method,
            &request_path,
            &body,
        ) {
            Ok(value) => Ok(value),
            Err(error @ AppBridgeRequestError::HttpStatus { .. }) => Err(error.to_string()),
            Err(first_error @ AppBridgeRequestError::Transport(_)) => {
                let replacement = self.discovery_connection()?;
                if replacement.generation_nonce == connection.generation_nonce {
                    return Err(first_error.to_string());
                }
                let replacement_path = credentialed_path(&replacement, path);
                self.transport
                    .request_json(
                        &replacement.app_bridge_base_url,
                        method,
                        &replacement_path,
                        &body,
                    )
                    .map_err(|error| error.to_string())
            }
        }
    }
}

fn credentialed_path(connection: &RuntimeConnection, path: &str) -> String {
    format!(
        "{path}{}credential={}",
        if path.contains('?') { '&' } else { '?' },
        connection.app_bridge_credential
    )
}

fn bridge_tool(capability: PluginCapability) -> Value {
    let tool_name = capability_tool_name(&capability);
    let input_schema = capability
        .input_schema
        .unwrap_or_else(|| json!({ "type": "object" }));
    json!({
        "name": tool_name,
        "description": capability.description.unwrap_or_else(|| {
            format!("Invoke app plugin capability {}.", capability.capability_id)
        }),
        "inputSchema": input_schema
    })
}

fn capability_tool_name(capability: &PluginCapability) -> String {
    capability.dynamic_tool_name.clone().unwrap_or_else(|| {
        format!(
            "app_plugin.{}.{}",
            capability.plugin_id, capability.capability_id
        )
    })
}

fn invocation_input(arguments: Value) -> Value {
    arguments.get("input").cloned().unwrap_or(arguments)
}

fn direct_capability(arguments: Value) -> std::result::Result<(PluginCapability, Value), String> {
    let plugin_id = required_string(&arguments, "plugin_id")?;
    let capability_id = required_string(&arguments, "capability_id")?;
    let input = arguments.get("input").cloned().unwrap_or(Value::Null);
    Ok((
        PluginCapability {
            plugin_id,
            capability_id,
            dynamic_tool_name: None,
            input_schema: None,
            availability: None,
            description: None,
        },
        input,
    ))
}

fn required_string(arguments: &Value, field: &str) -> std::result::Result<String, String> {
    arguments
        .get(field)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            format!("missing {field} in {arguments}; expected non-empty app bridge identity")
        })
}

fn require_protocol(protocol_major: u32) -> std::result::Result<(), String> {
    if protocol_major == APP_BRIDGE_PROTOCOL_MAJOR {
        return Ok(());
    }
    Err(format!(
        "app bridge protocol major {protocol_major}; expected {APP_BRIDGE_PROTOCOL_MAJOR}"
    ))
}

fn context_key(context: &McpInvocationContext) -> (String, String) {
    (
        context.owner_id().to_owned(),
        context.request_id().to_owned(),
    )
}

fn coordinator_for(root: PathBuf) -> AppRuntimeCoordinator {
    let launch_root = root.clone();
    let launched = Mutex::new(None::<std::process::Child>);
    AppRuntimeCoordinator::new(root, move |request: lumvise_app_core::ActivationRequest| {
        let mut launched = launched.lock().unwrap_or_else(|error| error.into_inner());
        // One process at a time; asking for its status also collects one that has ended.
        if let Some(child) = launched.as_mut()
            && child.try_wait()?.is_none()
        {
            return Ok(());
        }
        let executable = std::env::current_exe().map_err(|error| {
            lumvise_app_core::RuntimeCoordinatorError::Control(error.to_string())
        })?;
        let mut command = std::process::Command::new(executable);
        command
            .args(
                request
                    .background
                    .then_some(crate::product::BACKGROUND_LAUNCH_FLAG),
            )
            .env("LUMVISE_RUNTIME_ROOT", &launch_root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW: the relaunched app is a GUI process.
            command.creation_flags(0x0800_0000);
        }
        *launched = Some(command.spawn()?);
        Ok(())
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
struct FakeCatalogOnlyLauncher;

#[cfg(test)]
impl lumvise_app_core::RuntimeLauncher for FakeCatalogOnlyLauncher {
    fn launch(
        &self,
        _request: lumvise_app_core::ActivationRequest,
    ) -> Result<(), RuntimeCoordinatorError> {
        Err(RuntimeCoordinatorError::Control(
            "catalog fixture has no running app".into(),
        ))
    }
}

#[cfg(test)]
mod binding_connection_tests {
    use super::*;
    use crate::session_project_binding::SessionProjectBinding;
    use std::sync::mpsc::{Sender, channel};
    use std::time::{Duration, Instant};

    struct FakePendingPresenceLauncher {
        pending: Arc<AtomicBool>,
        entered: Sender<()>,
    }

    impl lumvise_app_core::RuntimeLauncher for FakePendingPresenceLauncher {
        fn launch(
            &self,
            _request: lumvise_app_core::ActivationRequest,
        ) -> Result<(), RuntimeCoordinatorError> {
            if !self.pending.load(Ordering::Acquire) {
                return Err(RuntimeCoordinatorError::Control(
                    "presence fixture starts offline".into(),
                ));
            }
            self.entered.send(()).unwrap();
            Ok(())
        }
    }

    #[test]
    fn presence_connection_wait_respects_the_tool_deadline_and_cancellation() {
        for cancel in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (entered, launched) = channel();
            let pending = Arc::new(AtomicBool::new(false));
            let config = AppBridgeConfig {
                connector_credential: None,
                connector_display_name: None,
                discovery_path: root.path().join(RUNTIME_DISCOVERY_FILE),
                coordinator: Arc::new(AppRuntimeCoordinator::new(
                    root.path(),
                    FakePendingPresenceLauncher {
                        pending: pending.clone(),
                        entered,
                    },
                )),
            };
            let binding = SessionProjectBinding::new(
                config,
                Some(root.path().to_string_lossy().into()),
                None,
            );
            assert!(binding.initialize().is_err());
            pending.store(true, Ordering::Release);
            let timeout = if cancel {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(100)
            };
            let context =
                McpInvocationContext::with_timeout("wait", "owner", "session", None, timeout);
            std::thread::scope(|scope| {
                let started = Instant::now();
                let pending = scope.spawn(|| binding.ensure_bound(&context));
                launched.recv_timeout(Duration::from_secs(1)).unwrap();
                if cancel {
                    context.cancellation().cancel();
                }
                let error = pending.join().unwrap().unwrap_err();
                assert!(started.elapsed() < Duration::from_secs(1), "{error}");
                assert!(
                    error.contains(if cancel { "cancelled" } else { "deadline" }),
                    "{error}"
                );
            });
            pending.store(false, Ordering::Release);
        }
    }
}
