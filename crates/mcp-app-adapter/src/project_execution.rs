//! Per-client project execution provider owned by the unified `lumvise mcp` role.
//!
//! The desktop App Runtime owns job state and dispatch. This module only registers
//! one project-scoped provider, executes the fixed semantic-artifact capability,
//! and publishes progress/results through the credentialed App Bridge.

use crate::AppBridgeConfig;
use lumvise_app_core::{
    CodexCliIsolation, SemanticArtifactTask, codex_assistant_workdir, isolated_mcp_args,
};
use lumvise_mcp_core::app_bridge_transport::{AppBridgeHttpMethod, AppBridgeHttpTransport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::watch;

mod command_queue;
#[cfg(test)]
mod follow_tests;
mod native_command;
#[cfg(test)]
mod tests;

const CAPABILITY: &str = "semantic.generate_functional_artifacts.v1";
const RECONNECT_DELAY: Duration = Duration::from_secs(1);
const RECONNECT_DELAY_CAP: Duration = Duration::from_secs(30);
const EXECUTION_DEADLINE: Duration = Duration::from_secs(60);
const LEASE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

const REGISTER_ENDPOINT: &str = "/api/project-execution/providers/register";
const NEXT_ENDPOINT: &str = "/api/project-execution/providers/next";
const PROGRESS_ENDPOINT: &str = "/api/project-execution/providers/progress";
const RESULT_ENDPOINT: &str = "/api/project-execution/providers/result";
const HEARTBEAT_ENDPOINT: &str = "/api/project-execution/providers/heartbeat";
const UNREGISTER_ENDPOINT: &str = "/api/project-execution/providers/unregister";

/// Configuration for one project provider attached to a per-client MCP broker.
#[derive(Clone, Debug)]
pub struct ProjectExecutionConfig {
    app_bridge: AppBridgeConfig,
    provider_id: String,
    project_root: PathBuf,
    native_llm_engine: Option<String>,
    reconnect: ReconnectBackoff,
}

impl ProjectExecutionConfig {
    /// Creates a provider for one exact project root.
    ///
    /// # Example
    ///
    /// ```no_run
    /// use lumvise_mcp_app_adapter::{AppBridgeConfig, ProjectExecutionConfig};
    /// let _config = ProjectExecutionConfig::new(
    ///     AppBridgeConfig::discovery(),
    ///     "mcp-client-1",
    ///     ".",
    /// );
    /// ```
    pub fn new(
        app_bridge: AppBridgeConfig,
        provider_id: impl Into<String>,
        project_root: impl AsRef<Path>,
    ) -> Self {
        Self {
            app_bridge,
            provider_id: provider_id.into(),
            project_root: project_root.as_ref().to_path_buf(),
            native_llm_engine: None,
            reconnect: ReconnectBackoff::new(RECONNECT_DELAY, RECONNECT_DELAY_CAP),
        }
    }

    /// Selects the local read-only LLM engine used by the fixed capability.
    pub fn with_native_llm_engine(mut self, engine: impl Into<String>) -> Self {
        self.native_llm_engine = Some(engine.into());
        self
    }

    fn validate(&self) -> Result<(), String> {
        if self.provider_id.trim().is_empty() {
            return Err("invalid project provider id ``; expected non-empty text".into());
        }
        if !self.project_root.is_dir() {
            return Err(format!(
                "invalid project root `{}`; expected an existing directory",
                self.project_root.display()
            ));
        }
        Ok(())
    }

    fn reconnect_after_quit(&mut self) -> Result<(), String> {
        if !self.app_bridge.is_terminal() {
            return Ok(());
        }
        // A coordinator remembers its quit generation; probe a fresh one without relaunching it.
        let app_bridge = self
            .app_bridge
            .clone()
            .with_runtime_root(self.app_bridge.runtime_root());
        let ready = app_bridge
            .coordinator()
            .try_ready_connection()
            .map_err(|error| error.to_string())?;
        if ready.is_none() {
            return Err("runtime is quitting; expected a ready replacement generation".into());
        }
        self.app_bridge = app_bridge;
        Ok(())
    }
}

/// Running project provider. Dropping it unregisters and joins the worker.
pub struct ProjectExecutionProvider {
    shutdown: watch::Sender<bool>,
    worker: Option<JoinHandle<()>>,
}

impl ProjectExecutionProvider {
    /// Starts the provider worker and returns once the worker owns its configuration.
    pub fn spawn(config: ProjectExecutionConfig) -> Result<Self, String> {
        config.validate()?;
        let (shutdown, receiver) = watch::channel(false);
        let worker = std::thread::Builder::new()
            .name("lumvise-mcp-project-execution".into())
            .spawn(move || run_worker(config, receiver))
            .map_err(|error| format!("failed to spawn project execution provider: {error}"))?;
        Ok(Self {
            shutdown,
            worker: Some(worker),
        })
    }
}

impl Drop for ProjectExecutionProvider {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

/// Keeps one provider registered for the project an MCP connection is bound to.
/// Dropped with the connection: the last provider unregisters and its worker is joined.
pub(crate) struct ProjectExecutionFollower {
    worker: Option<JoinHandle<()>>,
}

impl ProjectExecutionFollower {
    /// Follows `bound_roots` (`None` = unbound) until every sender is dropped.
    pub(crate) fn spawn(
        app_bridge: AppBridgeConfig,
        provider_id: String,
        native_llm_engine: String,
        bound_roots: Receiver<Option<String>>,
    ) -> Result<Self, String> {
        let worker = std::thread::Builder::new()
            .name("lumvise-mcp-project-follower".into())
            .spawn(move || {
                follow_bound_roots(app_bridge, &provider_id, &native_llm_engine, bound_roots)
            })
            .map_err(|error| format!("failed to spawn project execution follower: {error}"))?;
        Ok(Self {
            worker: Some(worker),
        })
    }
}

impl Drop for ProjectExecutionFollower {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn follow_bound_roots(
    app_bridge: AppBridgeConfig,
    provider_id: &str,
    native_llm_engine: &str,
    bound_roots: Receiver<Option<String>>,
) {
    let mut served: Option<String> = None;
    let mut provider: Option<ProjectExecutionProvider> = None;
    for bound in bound_roots {
        if bound == served {
            continue;
        }
        // Taking the old provider drops it: it unregisters before the new root registers.
        drop(provider.take());
        served = bound;
        let Some(root) = served.as_deref() else {
            continue;
        };
        let config = ProjectExecutionConfig::new(app_bridge.clone(), provider_id, root)
            .with_native_llm_engine(native_llm_engine);
        match ProjectExecutionProvider::spawn(config) {
            Ok(spawned) => provider = Some(spawned),
            Err(error) => {
                tracing::warn!(%error, %provider_id, "project execution provider not started for bound project")
            }
        }
    }
}

fn run_worker(config: ProjectExecutionConfig, shutdown: watch::Receiver<bool>) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "failed to build project execution runtime");
            return;
        }
    };
    runtime.block_on(run_provider(config, shutdown));
}

async fn run_provider(mut config: ProjectExecutionConfig, mut shutdown: watch::Receiver<bool>) {
    let client = AppBridgeHttpTransport::new();
    let mut reconnect = config.reconnect.clone();
    loop {
        if *shutdown.borrow() {
            return;
        }
        let wait = match run_connected(&client, &mut config, &mut reconnect, &mut shutdown).await {
            // Only the shutdown signal ends a connection without error.
            Ok(()) => return,
            Err(error) => {
                let (wait, log) = reconnect.after_failure();
                if log {
                    tracing::warn!(%error, provider_id = %config.provider_id, retry_in = ?wait, "project execution provider reconnecting");
                }
                wait
            }
        };
        if wait_or_shutdown(&mut shutdown, wait).await {
            return;
        }
    }
}

/// Paces reconnects: each consecutive failure doubles the wait up to `cap`, and a successful
/// registration restarts it at `base`.
#[derive(Clone, Debug)]
struct ReconnectBackoff {
    base: Duration,
    cap: Duration,
    next: Duration,
    logged: Option<Duration>,
    #[cfg(test)]
    waits: Option<std::sync::Arc<std::sync::Mutex<Vec<Duration>>>>,
}

impl ReconnectBackoff {
    fn new(base: Duration, cap: Duration) -> Self {
        Self {
            base,
            cap,
            next: base,
            logged: None,
            #[cfg(test)]
            waits: None,
        }
    }

    /// Returns the wait after a failed attempt, and whether to log it: once per distinct wait,
    /// so a retry held at the cap stays silent.
    fn after_failure(&mut self) -> (Duration, bool) {
        let wait = self.next;
        #[cfg(test)]
        if let Some(waits) = &self.waits {
            waits.lock().unwrap().push(wait);
        }
        let log = self.logged != Some(wait);
        self.logged = Some(wait);
        self.next = (wait * 2).min(self.cap);
        (wait, log)
    }

    fn reset(&mut self) {
        self.next = self.base;
        self.logged = None;
    }
}

#[cfg(test)]
impl ProjectExecutionConfig {
    /// Shortens the reconnect schedule and records every wait the provider chooses.
    fn with_reconnect_backoff(
        mut self,
        base: Duration,
        cap: Duration,
        waits: std::sync::Arc<std::sync::Mutex<Vec<Duration>>>,
    ) -> Self {
        self.reconnect = ReconnectBackoff {
            waits: Some(waits),
            ..ReconnectBackoff::new(base, cap)
        };
        self
    }
}

async fn run_connected(
    client: &AppBridgeHttpTransport,
    config: &mut ProjectExecutionConfig,
    reconnect: &mut ReconnectBackoff,
    shutdown: &mut watch::Receiver<bool>,
) -> Result<(), String> {
    config.reconnect_after_quit()?;
    let connection: ProviderConnection = post_json(
        client,
        config,
        REGISTER_ENDPOINT,
        &RegisterRequest {
            provider_id: &config.provider_id,
            project_root: &config.project_root.to_string_lossy(),
            capabilities: [CAPABILITY],
        },
    )
    .await?;
    reconnect.reset();
    tracing::info!(provider_id = %config.provider_id, project_root = %config.project_root.display(), "registered project execution provider");
    let mut queue = command_queue::ProjectCommandQueue::default();
    loop {
        let request = AuthenticatedRequest {
            provider_id: &config.provider_id,
            connection_token: &connection.connection_token,
            timeout_ms: 2_000,
        };
        let next = async {
            if let Some(command) = queue.pop() {
                return Ok(NextResponse {
                    command: Some(command),
                });
            }
            post_json::<_, NextResponse>(client, config, NEXT_ENDPOINT, &request).await
        };
        let response = tokio::select! {
            response = next => response?,
            _ = shutdown.changed() => break,
        };
        let Some(command) = response.command else {
            continue;
        };
        let job_id = match &command {
            ProjectExecutionCommand::Execute { job_id, .. } => job_id.clone(),
            ProjectExecutionCommand::Cancel { .. } => continue,
        };
        tokio::select! {
            result = execute_command(client, config, &connection, command) => result?,
            result = wait_for_job_cancellation(client, config, &connection, &job_id, &mut queue) => result?,
            _ = shutdown.changed() => break,
        }
    }

    let _ = post_json::<_, Value>(
        client,
        config,
        UNREGISTER_ENDPOINT,
        &ProviderAuthentication {
            provider_id: &config.provider_id,
            connection_token: &connection.connection_token,
        },
    )
    .await;
    Ok(())
}

async fn wait_for_job_cancellation(
    client: &AppBridgeHttpTransport,
    config: &ProjectExecutionConfig,
    connection: &ProviderConnection,
    job_id: &str,
    queue: &mut command_queue::ProjectCommandQueue,
) -> Result<(), String> {
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let request = AuthenticatedRequest {
            provider_id: &config.provider_id,
            connection_token: &connection.connection_token,
            timeout_ms: 0,
        };
        let response: NextResponse = post_json(client, config, NEXT_ENDPOINT, &request).await?;
        if response
            .command
            .is_some_and(|command| queue.observe(command, job_id))
        {
            return Ok(());
        }
    }
}

async fn execute_command(
    client: &AppBridgeHttpTransport,
    config: &ProjectExecutionConfig,
    connection: &ProviderConnection,
    command: ProjectExecutionCommand,
) -> Result<(), String> {
    match command {
        ProjectExecutionCommand::Execute {
            job_id,
            capability_id,
            input,
        } if capability_id == CAPABILITY => {
            post_progress(client, config, connection, &job_id).await?;
            let result = execute_with_heartbeat(client, config, connection, input).await?;
            post_result(client, config, connection, &job_id, result).await
        }
        ProjectExecutionCommand::Execute {
            job_id,
            capability_id,
            ..
        } => {
            post_failure(
                client,
                config,
                connection,
                &job_id,
                format!("unsupported project capability `{capability_id}`"),
            )
            .await
        }
        ProjectExecutionCommand::Cancel { job_id } => {
            tracing::info!(%job_id, "project execution cancellation observed");
            Ok(())
        }
    }
}

async fn execute_with_heartbeat(
    client: &AppBridgeHttpTransport,
    config: &ProjectExecutionConfig,
    connection: &ProviderConnection,
    input: Value,
) -> Result<NativeCommandResult, String> {
    let execution = execute_semantic_artifacts(
        input,
        &config.project_root,
        config.native_llm_engine.as_deref(),
    );
    tokio::pin!(execution);
    let mut heartbeat = tokio::time::interval(LEASE_HEARTBEAT_INTERVAL);
    heartbeat.tick().await;
    loop {
        tokio::select! {
            result = &mut execution => return Ok(result),
            _ = heartbeat.tick() => {
                post_json::<_, Value>(
                    client,
                    config,
                    HEARTBEAT_ENDPOINT,
                    &ProviderAuthentication {
                        provider_id: &config.provider_id,
                        connection_token: &connection.connection_token,
                    },
                ).await?;
            }
        }
    }
}

async fn post_progress(
    client: &AppBridgeHttpTransport,
    config: &ProjectExecutionConfig,
    connection: &ProviderConnection,
    job_id: &str,
) -> Result<(), String> {
    post_json::<_, Value>(
        client,
        config,
        PROGRESS_ENDPOINT,
        &ProgressRequest {
            provider_id: &config.provider_id,
            connection_token: &connection.connection_token,
            job_id,
            message: "local semantic artifact generation started",
        },
    )
    .await
    .map(|_| ())
}

async fn post_result(
    client: &AppBridgeHttpTransport,
    config: &ProjectExecutionConfig,
    connection: &ProviderConnection,
    job_id: &str,
    result: NativeCommandResult,
) -> Result<(), String> {
    if result.ok {
        return post_json::<_, Value>(
            client,
            config,
            RESULT_ENDPOINT,
            &ResultRequest {
                provider_id: &config.provider_id,
                connection_token: &connection.connection_token,
                job_id,
                ok: true,
                output: Some(result.output),
                error: None,
            },
        )
        .await
        .map(|_| ());
    }
    let error = result.output["error"]
        .as_str()
        .unwrap_or(&result.summary)
        .to_owned();
    post_failure(client, config, connection, job_id, error).await
}

async fn post_failure(
    client: &AppBridgeHttpTransport,
    config: &ProjectExecutionConfig,
    connection: &ProviderConnection,
    job_id: &str,
    error: String,
) -> Result<(), String> {
    post_json::<_, Value>(
        client,
        config,
        RESULT_ENDPOINT,
        &ResultRequest {
            provider_id: &config.provider_id,
            connection_token: &connection.connection_token,
            job_id,
            ok: false,
            output: None,
            error: Some(error),
        },
    )
    .await
    .map(|_| ())
}

async fn post_json<T, R>(
    client: &AppBridgeHttpTransport,
    config: &ProjectExecutionConfig,
    endpoint: &str,
    body: &T,
) -> Result<R, String>
where
    T: Serialize + ?Sized,
    R: for<'de> Deserialize<'de>,
{
    let connection = config.app_bridge.current_connection()?;
    let path = format!("{endpoint}?credential={}", connection.app_bridge_credential);
    let body = serde_json::to_value(body)
        .map_err(|error| format!("invalid project execution request for `{endpoint}`: {error}"))?;
    let response = client
        .request_json(
            &connection.app_bridge_base_url,
            AppBridgeHttpMethod::Post,
            &path,
            &body,
        )
        .map_err(|error| {
            format!(
                "project execution endpoint `{}{endpoint}` failed: {error}",
                connection.app_bridge_base_url
            )
        })?;
    serde_json::from_value(response)
        .map_err(|error| format!("invalid project execution response from `{endpoint}`: {error}"))
}

async fn wait_or_shutdown(shutdown: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        _ = shutdown.changed() => true,
    }
}

struct NativeCommandResult {
    ok: bool,
    summary: String,
    output: Value,
}

async fn execute_semantic_artifacts(
    input: Value,
    project_root: &Path,
    engine_hint: Option<&str>,
) -> NativeCommandResult {
    let request = match SemanticArtifactTask::prepare(input, project_root) {
        Ok(request) => request,
        Err(error) => return invalid_request(error.to_string()),
    };
    let generated = run_native_llm(&request, project_root, engine_hint).await;
    match generated.and_then(|response| request.parse_response(&response)) {
        Ok(output) => NativeCommandResult {
            ok: true,
            summary: format!(
                "generated functional artifacts for `{}`",
                request.target_id()
            ),
            output: json!(output),
        },
        Err(error) => NativeCommandResult {
            ok: false,
            summary: format!(
                "failed to generate functional artifacts for `{}`",
                request.target_id()
            ),
            output: json!({"error": error}),
        },
    }
}

async fn run_native_llm(
    request: &SemanticArtifactTask,
    project_root: &Path,
    engine_hint: Option<&str>,
) -> Result<String, String> {
    let engine = NativeLlmEngine::parse(engine_hint)?;
    let output_path = native_llm_output_path(&request.target_id());
    let prompt = request.prompt();
    let (native_llm, _isolation) = engine.generation_command(project_root, &output_path, prompt)?;
    // CREATE_NO_WINDOW: no console window for the LLM CLI.
    #[cfg(windows)]
    let native_llm = {
        let mut command = native_llm;
        command.creation_flags(0x0800_0000);
        command
    };
    let output = native_command::capture_native_command(native_llm, EXECUTION_DEADLINE)
        .await
        .map_err(|error| format!("native {} LLM: {error}", engine.name()))?;
    if !output.status.success() {
        return Err(format!(
            "native {} LLM exited with status {:?}: {}",
            engine.name(),
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let file_output = tokio::fs::read_to_string(&output_path)
        .await
        .unwrap_or_default();
    let _ = tokio::fs::remove_file(output_path).await;
    let output = if file_output.trim().is_empty() {
        String::from_utf8_lossy(&output.stdout).into_owned()
    } else {
        file_output
    };
    extract_response(&output)
        .ok_or_else(|| format!("native {} LLM returned no response", engine.name()))
}

#[derive(Clone, Copy)]
enum NativeLlmEngine {
    Codex,
    Claude,
    Gemini,
}

impl NativeLlmEngine {
    fn parse(hint: Option<&str>) -> Result<Self, String> {
        let hint = hint
            .map(str::to_owned)
            .or_else(|| std::env::var("LUMVISE_NATIVE_LLM_ENGINE").ok())
            .unwrap_or_else(|| "codex".into());
        match hint
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "codex" | "openai" | "openai_codex" => Ok(Self::Codex),
            "claude" | "anthropic" => Ok(Self::Claude),
            "gemini" | "google" => Ok(Self::Gemini),
            other => Err(format!("unsupported native LLM engine `{other}`")),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Gemini => "gemini",
        }
    }

    fn generation_command(
        self,
        project_root: &Path,
        output_path: &Path,
        prompt: String,
    ) -> Result<(Command, Option<CodexCliIsolation>), String> {
        let (executable, args) = self.command_and_args(output_path, prompt);
        let mut command = Command::new(executable);
        command.args(args);
        if matches!(self, Self::Gemini) {
            command.current_dir(project_root);
            return Ok((command, None));
        }
        if matches!(self, Self::Claude) {
            command.current_dir(codex_assistant_workdir().map_err(|error| error.to_string())?);
            return Ok((command, None));
        }
        let isolation = CodexCliIsolation::for_generation().map_err(|error| error.to_string())?;
        isolation.apply(command.as_std_mut());
        Ok((command, Some(isolation)))
    }

    fn command_and_args(self, output_path: &Path, prompt: String) -> (String, Vec<String>) {
        match self {
            Self::Codex => (
                command_from_env("LUMVISE_NATIVE_LLM_CODEX_COMMAND", "codex"),
                vec![
                    // App-owned jobs must not invoke the desktop agent's completion notification recursively.
                    "-c".into(),
                    "notify=[]".into(),
                    "exec".into(),
                    "--skip-git-repo-check".into(),
                    "--sandbox".into(),
                    "read-only".into(),
                    "--json".into(),
                    "-o".into(),
                    output_path.to_string_lossy().into_owned(),
                    prompt,
                ],
            ),
            Self::Claude => (
                command_from_env("LUMVISE_NATIVE_LLM_CLAUDE_COMMAND", "claude"),
                vec![
                    "-p".into(),
                    prompt,
                    "--output-format".into(),
                    "json".into(),
                    "--permission-mode".into(),
                    "plan".into(),
                ]
                .into_iter()
                .chain(isolated_mcp_args(&[]))
                .collect(),
            ),
            Self::Gemini => (
                command_from_env("LUMVISE_NATIVE_LLM_GEMINI_COMMAND", "gemini"),
                vec![
                    "--prompt".into(),
                    prompt,
                    "--output-format".into(),
                    "json".into(),
                    "--approval-mode".into(),
                    "plan".into(),
                    "--sandbox".into(),
                ],
            ),
        }
    }
}

fn command_from_env(variable: &str, default: &str) -> String {
    std::env::var(variable)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.into())
}

fn extract_response(output: &str) -> Option<String> {
    let trimmed = output.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(value) = serde_json::from_str::<Value>(trimmed)
        && let Some(response) = response_from_json(&value)
    {
        return Some(response);
    }
    for line in trimmed.lines().rev() {
        let Ok(value) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if let Some(response) = response_from_json(&value) {
            return Some(response);
        }
    }
    Some(trimmed.to_owned())
}

fn response_from_json(value: &Value) -> Option<String> {
    [
        "/assistant_response",
        "/response",
        "/result",
        "/final_response",
        "/answer",
        "/content",
        "/message",
        "/output_text",
        "/text",
    ]
    .iter()
    .find_map(|pointer| value.pointer(pointer).and_then(Value::as_str))
    .map(str::to_owned)
}

fn native_llm_output_path(request_id: &str) -> PathBuf {
    let request_id = request_id
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    std::env::temp_dir().join(format!(
        "lumvise-semantic-artifacts-{request_id}-{}.json",
        std::process::id()
    ))
}

fn invalid_request(error: String) -> NativeCommandResult {
    NativeCommandResult {
        ok: false,
        summary: "invalid predefined semantic artifact request".into(),
        output: json!({"error": error}),
    }
}

#[derive(Serialize)]
struct RegisterRequest<'a> {
    provider_id: &'a str,
    project_root: &'a str,
    capabilities: [&'a str; 1],
}

#[derive(Deserialize)]
struct ProviderConnection {
    connection_token: String,
}

#[derive(Serialize)]
struct AuthenticatedRequest<'a> {
    provider_id: &'a str,
    connection_token: &'a str,
    timeout_ms: u64,
}

#[derive(Serialize)]
struct ProviderAuthentication<'a> {
    provider_id: &'a str,
    connection_token: &'a str,
}

#[derive(Deserialize)]
struct NextResponse {
    command: Option<ProjectExecutionCommand>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ProjectExecutionCommand {
    Execute {
        job_id: String,
        capability_id: String,
        input: Value,
    },
    Cancel {
        job_id: String,
    },
}

#[derive(Serialize)]
struct ProgressRequest<'a> {
    provider_id: &'a str,
    connection_token: &'a str,
    job_id: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct ResultRequest<'a> {
    provider_id: &'a str,
    connection_token: &'a str,
    job_id: &'a str,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}
