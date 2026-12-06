//! Connection-scoped project selection and registry renewal. Only the MCP
//! adapter calls initialize/select/close; publication and heartbeat stay here.

use crate::AppBridgeConfig;
use lumvise_contracts::{
    HeartbeatRequest, McpInstanceStatus, RegisterMcpRequest, RegisterMcpResponse,
};
use lumvise_mcp_core::app_bridge_transport::{AppBridgeHttpMethod, AppBridgeHttpTransport};
use lumvise_mcp_core::{McpApplicationError, McpInvocationContext};
use serde::Serialize;
use serde_json::{Value, json};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const RENEWAL_INTERVAL: Duration = Duration::from_secs(10);
static NEXT_CONNECTION: AtomicU64 = AtomicU64::new(1);

pub(crate) trait ProjectRegistryPort: Send + Sync {
    fn runtime_generation(&self) -> Option<String> {
        None
    }
    fn connect_generation(&self, context: &McpInvocationContext) -> Result<String, String>;
    /// Whether the app answers now; implicit bindings never launch or wait for it.
    fn runtime_ready(&self) -> bool {
        true
    }
    fn directory_exists(&self, path: &Path) -> bool;
    /// Returns the generation of the connection that acknowledged registration.
    fn register(&self, connection_id: &str, root: &str) -> Result<String, String>;
    fn heartbeat(
        &self,
        connection_id: &str,
        root: &str,
        status: McpInstanceStatus,
    ) -> Result<(), String>;
}

struct AppProjectRegistry {
    config: AppBridgeConfig,
}

impl AppProjectRegistry {
    fn publish(
        &self,
        endpoint: &str,
        body: impl Serialize,
        id: &str,
        root: &str,
        status: McpInstanceStatus,
    ) -> Result<String, String> {
        let connection = self.config.current_connection()?;
        let response = self.request_acknowledgement(&connection, endpoint, body)?;
        if response.accepted
            && response.instance.instance_id == id
            && response.instance.project_root == root
            && response.instance.status == status
        {
            return Ok(connection.generation_nonce);
        }
        Err(format!(
            "MCP registry acknowledgement {response:?}: expected accepted {id:?}, {root:?}, {status:?}"
        ))
    }

    fn request_acknowledgement(
        &self,
        connection: &lumvise_app_core::RuntimeConnection,
        endpoint: &str,
        body: impl Serialize,
    ) -> Result<RegisterMcpResponse, String> {
        let path = format!("{endpoint}?credential={}", connection.app_bridge_credential);
        let body = serde_json::to_value(body).map_err(|error| error.to_string())?;
        let response = AppBridgeHttpTransport::new()
            .request_json(
                &connection.app_bridge_base_url,
                AppBridgeHttpMethod::Post,
                &path,
                &body,
            )
            .map_err(|error| error.to_string())?;
        serde_json::from_value(response).map_err(|error| {
            format!("MCP registry {endpoint}: expected registration acknowledgement: {error}")
        })
    }
}

impl ProjectRegistryPort for AppProjectRegistry {
    fn connect_generation(&self, context: &McpInvocationContext) -> Result<String, String> {
        let cancellation = context.cancellation();
        self.config
            .current_connection_until(
                std::time::Instant::now() + context.remaining(),
                cancellation.as_atomic(),
            )
            .map(|connection| connection.generation_nonce)
    }

    fn runtime_generation(&self) -> Option<String> {
        self.config
            .probe_ready_generation()
            .ok()
            .flatten()
            .map(|connection| connection.generation_nonce)
    }
    fn runtime_ready(&self) -> bool {
        matches!(self.config.probe_ready_generation(), Ok(Some(_)))
    }

    fn directory_exists(&self, path: &Path) -> bool {
        path.is_dir()
    }

    fn register(&self, connection_id: &str, root: &str) -> Result<String, String> {
        let request = RegisterMcpRequest {
            connector_credential: self.config.connector_credential.clone(),
            instance_id: connection_id.into(),
            project_root: root.into(),
            display_name: self.config.connector_display_name.clone(),
            capabilities: vec![],
            control_channel: None,
        };
        self.publish(
            "/api/mcp/register",
            request,
            connection_id,
            root,
            McpInstanceStatus::Starting,
        )
    }

    fn heartbeat(
        &self,
        connection_id: &str,
        root: &str,
        status: McpInstanceStatus,
    ) -> Result<(), String> {
        let request = HeartbeatRequest {
            connector_credential: self.config.connector_credential.clone(),
            instance_id: connection_id.into(),
            project_root: root.into(),
            status: status.clone(),
        };
        self.publish("/api/mcp/heartbeat", request, connection_id, root, status)
            .map(|_| ())
    }
}

#[derive(Default)]
struct BindingPublication {
    runtime_generation: Option<String>,
    initialized: bool,
    explicit: bool,
    project_root: Option<String>,
    ready: bool,
}

struct BindingOwner {
    connection_id: String,
    initial_root: Option<String>,
    default_root: Option<String>,
    registry: Arc<dyn ProjectRegistryPort>,
    closed: AtomicBool,
    publication: Mutex<BindingPublication>,
    wake: Condvar,
    wake_lock: Mutex<()>,
}

pub(crate) struct SessionProjectBinding {
    owner: Arc<BindingOwner>,
    worker: Option<JoinHandle<()>>,
    startup_error: Option<String>,
}

impl SessionProjectBinding {
    pub(crate) fn connection_id(&self) -> &str {
        &self.owner.connection_id
    }

    pub(crate) fn new(
        config: AppBridgeConfig,
        initial_root: Option<String>,
        default_root: Option<String>,
    ) -> Self {
        Self::with_registry(
            Arc::new(AppProjectRegistry { config }),
            initial_root,
            default_root,
        )
    }

    pub(crate) fn with_registry(
        registry: Arc<dyn ProjectRegistryPort>,
        initial_root: Option<String>,
        default_root: Option<String>,
    ) -> Self {
        let owner = Arc::new(BindingOwner::new(registry, initial_root, default_root));
        let worker_owner = owner.clone();
        let worker = std::thread::Builder::new()
            .name("lumvise-mcp-project-presence".into())
            .spawn(move || renew_until_closed(worker_owner));
        let (worker, startup_error) =
            worker
                .map(|worker| (Some(worker), None))
                .unwrap_or_else(|error| {
                    (
                        None,
                        Some(format!("MCP presence worker unavailable: {error}")),
                    )
                });
        Self {
            owner,
            worker,
            startup_error,
        }
    }

    pub(crate) fn initialize(&self) -> Result<(), String> {
        if let Some(error) = &self.startup_error {
            return Err(error.clone());
        }
        let mut publication = self.owner.lock()?;
        self.owner.ensure_open()?;
        if publication.initialized {
            return Ok(());
        }
        publication.initialized = true;
        if let Some(root) = &self.owner.initial_root {
            // Explicit CLI paths retain their existing directory validation and exact identity.
            self.owner.validate_directory(root, false)?;
            publication.explicit = true;
            self.owner.replace(&mut publication, Some(root.clone()))?;
        } else if let Err(error) = self.owner.adopt_default(&mut publication) {
            tracing::warn!(event="mcp_project_presence_default_failed", %error);
        }
        Ok(())
    }

    pub(crate) fn select(&self, arguments: Value) -> Result<Value, McpApplicationError> {
        let root = self.validated_selection(&arguments)?;
        let mut publication = self.owner.lock().map_err(McpApplicationError::invocation)?;
        if !publication.initialized {
            return Err(McpApplicationError::invocation(
                "set_current_project requires a completed MCP initialization",
            ));
        }
        publication.explicit = true;
        self.owner
            .replace(&mut publication, root)
            .map_err(McpApplicationError::invocation)?;
        Ok(
            json!({"connection_id":self.owner.connection_id, "project_root":publication.project_root,
            "binding_status":if publication.ready { "ready" } else { "unbound" }}),
        )
    }

    /// Recovers presence before dispatch, including calls without a project argument.
    /// Example: `binding.ensure_bound(context)?` before a controlled tool invocation.
    pub(crate) fn ensure_bound(&self, context: &McpInvocationContext) -> Result<(), String> {
        self.owner.ensure_open()?;
        // The renewal worker owns recovery while its registry I/O holds this lock.
        let Ok(mut publication) = self.owner.publication.try_lock() else {
            return Ok(());
        };
        if !publication.initialized {
            return Ok(());
        }
        if publication.project_root.is_some() {
            // A nonblocking probe can miss a restarting host; resolve it before dispatch.
            let current = self.owner.registry.connect_generation(context)?;
            self.owner.recover_generation(&mut publication, &current)?;
        }
        if !publication.ready && publication.project_root.is_some() {
            self.owner.renew(&mut publication)?;
        }
        self.owner.adopt_default(&mut publication)
    }

    /// Follows the root a tool call names until the client selects explicitly;
    /// e.g. `observe(&json!({"project_root":"/work/repo"}))`. Never fails the call.
    pub(crate) fn observe(&self, arguments: &Value) {
        let Some(root) = observed_root(arguments) else {
            return;
        };
        // Presence inference must not queue a tool behind a slow registry heartbeat.
        let Ok(mut publication) = self.owner.publication.try_lock() else {
            return;
        };
        if !publication.initialized
            || publication.explicit
            || (publication.ready && publication.project_root.as_deref() == Some(root))
            || !self.owner.registry.runtime_ready()
            || self.owner.validate_directory(root, true).is_err()
        {
            return;
        }
        if let Err(error) = self.owner.replace(&mut publication, Some(root.into())) {
            tracing::warn!(event="mcp_project_presence_observation_failed", %error);
        }
    }

    fn validated_selection(
        &self,
        arguments: &Value,
    ) -> Result<Option<String>, McpApplicationError> {
        let root = parse_selection(arguments).map_err(McpApplicationError::invalid_params)?;
        if let Some(root) = &root {
            self.owner
                .validate_directory(root, true)
                .map_err(McpApplicationError::invalid_params)?;
        }
        Ok(root)
    }

    pub(crate) fn close(&self) {
        // Set before taking any publication lock: EOF must fence blocked registry I/O.
        self.owner.closed.store(true, Ordering::Release);
        let _wake_guard = self.owner.wake_lock.lock();
        self.owner.wake.notify_all();
    }
}

impl Drop for SessionProjectBinding {
    fn drop(&mut self) {
        self.close();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl BindingOwner {
    fn new(
        registry: Arc<dyn ProjectRegistryPort>,
        initial_root: Option<String>,
        default_root: Option<String>,
    ) -> Self {
        Self {
            connection_id: new_connection_id(),
            initial_root,
            default_root,
            registry,
            closed: AtomicBool::new(false),
            publication: Mutex::new(BindingPublication::default()),
            wake: Condvar::new(),
            wake_lock: Mutex::new(()),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, BindingPublication>, String> {
        self.publication
            .lock()
            .map_err(|_| "MCP binding publication lock unavailable".into())
    }

    fn ensure_open(&self) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("MCP connection is closed; expected an open initialized connection".into());
        }
        Ok(())
    }

    fn validate_directory(&self, root: &str, require_absolute: bool) -> Result<(), String> {
        // Online selections identify graphs, never filesystem paths. The selected
        // semantic adapter checks current account access on every graph operation.
        if let Some(id) = root.strip_prefix("lumvise://projects/") {
            let canonical = id.len() == 36
                && id.bytes().enumerate().all(|(index, byte)| {
                    if [8, 13, 18, 23].contains(&index) {
                        byte == b'-'
                    } else {
                        byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
                    }
                });
            return if canonical {
                Ok(())
            } else {
                Err(format!(
                    "project_root {root:?}: expected lumvise://projects/canonical-UUID"
                ))
            };
        }
        if root.is_empty()
            || root.trim() != root
            || (require_absolute && !Path::new(root).is_absolute())
            || !self.registry.directory_exists(Path::new(root))
        {
            return Err(format!(
                "project_root {root:?}: expected an existing {}directory",
                if require_absolute { "absolute " } else { "" }
            ));
        }
        Ok(())
    }

    /// Registers the client's own workspace while nothing is bound or selected,
    /// so a reconnected client is present before its agent names a project.
    fn adopt_default(&self, publication: &mut BindingPublication) -> Result<(), String> {
        let Some(root) = &self.default_root else {
            return Ok(());
        };
        if !publication.initialized
            || publication.explicit
            || publication.project_root.is_some()
            || !self.registry.runtime_ready()
            || self.validate_directory(root, true).is_err()
        {
            return Ok(());
        }
        self.replace(publication, Some(root.clone()))
    }

    fn retire(&self, publication: &mut BindingPublication) -> Result<(), String> {
        let Some(root) = publication.project_root.as_deref() else {
            return Ok(());
        };
        let current = self.registry.runtime_generation();
        if current.is_none() || current == publication.runtime_generation {
            self.registry
                .heartbeat(&self.connection_id, root, McpInstanceStatus::Unavailable)?;
        }
        publication.project_root = None;
        publication.ready = false;
        publication.runtime_generation = None;
        Ok(())
    }

    fn replace(
        &self,
        publication: &mut BindingPublication,
        root: Option<String>,
    ) -> Result<(), String> {
        self.ensure_open()?;
        if publication.project_root == root {
            return self.renew(publication);
        }
        self.retire(publication)?;
        self.ensure_open()?;
        let Some(root) = root else {
            return Ok(());
        };
        self.publish_ready(publication, root)
    }

    fn publish_ready(
        &self,
        publication: &mut BindingPublication,
        root: String,
    ) -> Result<(), String> {
        publication.ready = false;
        publication.project_root = Some(root.clone());
        let generation = self.registry.register(&self.connection_id, &root)?;
        // Keep the acknowledged generation even if Ready fails: retry its heartbeat,
        // never undo a same-runtime revocation by registering again.
        publication.runtime_generation = Some(generation);
        self.ensure_open_or_retire(publication)?;
        self.publish_heartbeat(publication, &root)
    }

    fn recover_runtime(&self, publication: &mut BindingPublication) -> Result<bool, String> {
        let Some(current) = self.registry.runtime_generation() else {
            return Ok(false);
        };
        self.recover_generation(publication, &current)
    }

    fn recover_generation(
        &self,
        publication: &mut BindingPublication,
        current: &str,
    ) -> Result<bool, String> {
        if publication.runtime_generation.as_deref() == Some(current) {
            return Ok(false);
        }
        // Re-register only after restart; a same-runtime rejection remains an error.
        let Some(root) = publication.project_root.clone() else {
            return Ok(false);
        };
        self.publish_ready(publication, root).map(|()| true)
    }

    fn ensure_open_or_retire(&self, publication: &mut BindingPublication) -> Result<(), String> {
        if let Err(error) = self.ensure_open() {
            let _ = self.retire(publication);
            return Err(error);
        }
        Ok(())
    }

    fn renew(&self, publication: &mut BindingPublication) -> Result<(), String> {
        self.ensure_open()?;
        if self.recover_runtime(publication)? {
            return Ok(());
        }
        let Some(root) = publication.project_root.clone() else {
            return Ok(());
        };
        if publication.runtime_generation.is_none() {
            return self.publish_ready(publication, root);
        }
        self.publish_heartbeat(publication, &root)
    }

    fn publish_heartbeat(
        &self,
        publication: &mut BindingPublication,
        root: &str,
    ) -> Result<(), String> {
        self.registry
            .heartbeat(&self.connection_id, root, McpInstanceStatus::Ready)?;
        self.ensure_open_or_retire(publication)?;
        publication.ready = true;
        Ok(())
    }
}

fn renew_until_closed(owner: Arc<BindingOwner>) {
    while wait_for_renewal(&owner).is_ok() {
        let Ok(mut publication) = owner.lock() else {
            return;
        };
        if owner.closed.load(Ordering::Acquire) {
            let _ = owner.retire(&mut publication);
            return;
        }
        if let Err(error) = owner.renew(&mut publication) {
            tracing::warn!(event="mcp_project_presence_renewal_failed", %error);
        }
        if let Err(error) = owner.adopt_default(&mut publication) {
            tracing::warn!(event="mcp_project_presence_default_failed", %error);
        }
    }
}

fn wait_for_renewal(owner: &BindingOwner) -> Result<(), String> {
    let wake_guard = owner
        .wake_lock
        .lock()
        .map_err(|_| "MCP renewal lock unavailable")?;
    let _renewal_wait = owner
        .wake
        .wait_timeout_while(wake_guard, RENEWAL_INTERVAL, |_| {
            !owner.closed.load(Ordering::Acquire)
        })
        .map_err(|_| "MCP renewal wait unavailable")?;
    Ok(())
}

fn parse_selection(arguments: &Value) -> Result<Option<String>, String> {
    let invalid = || {
        format!(
            "set_current_project input {arguments}: expected only required project_root string or null"
        )
    };
    let object = arguments.as_object().ok_or_else(invalid)?;
    if object.len() != 1 {
        return Err(invalid());
    }
    match object.get("project_root") {
        Some(Value::Null) => Ok(None),
        Some(Value::String(root)) => Ok(Some(canonical_project_root(root))),
        _ => Err(invalid()),
    }
}

/// Resolves symlinks in an existing filesystem root so `/tmp/x` and `/private/tmp/x`
/// name one project; online `lumvise://` IDs and missing paths pass through unchanged.
pub(crate) fn canonical_project_root(root: &str) -> String {
    if root.starts_with("lumvise://") || !Path::new(root).is_absolute() {
        return root.to_owned();
    }
    std::fs::canonicalize(root)
        .ok()
        .and_then(|path| path.to_str().map(str::to_owned))
        .unwrap_or_else(|| root.to_owned())
}

/// Canonicalizes a tool call's `project_root`, top-level or inside a nested `input`.
pub(crate) fn canonicalize_argument_roots(arguments: &mut Value) {
    // Mirrors observed_root: a nested `input` object carries the invocation's root.
    let target = if arguments.get("input").is_some_and(Value::is_object) {
        &mut arguments["input"]
    } else {
        arguments
    };
    if let Some(Value::String(root)) = target.get_mut("project_root") {
        *root = canonical_project_root(root);
    }
}

fn observed_root(arguments: &Value) -> Option<&str> {
    // Mirrors the bridge's invocation input: a nested `input` object wins.
    arguments
        .get("input")
        .unwrap_or(arguments)
        .get("project_root")
        .and_then(Value::as_str)
}

fn new_connection_id() -> String {
    let created = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let sequence = NEXT_CONNECTION.fetch_add(1, Ordering::Relaxed);
    format!("mcp-connection-{}-{created}-{sequence}", std::process::id())
}

#[cfg(test)]
pub(crate) mod tests;
