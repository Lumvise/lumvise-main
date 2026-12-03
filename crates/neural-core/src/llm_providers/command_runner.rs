use crate::config::{LlmProviderConfig, SpawnConfig};
use crate::error::{NeuralError, Result};
use crate::llm_providers::contract::ProviderCallControl;
use crate::llm_providers::{LlmRequest, LlmResponse};
use crate::process::{
    ProcessFailureDiagnostics, SupervisedChild, await_pipe, cli_command, read_pipe, write_stdin,
};
use serde_json::Value;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct ProviderCommandRunner {
    spawn: SpawnConfig,
    environment: Vec<(OsString, OsString)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderCommandOutput {
    pub stdout: String,
    pub stderr: String,
}

pub type ProviderStdoutLineSink<'a> = dyn FnMut(String) -> Result<()> + 'a;
/// Injectable command boundary used for provider inventory and utilization
/// probes. Production calls keep the existing timeout and spawn policy.
pub trait LlmCommandTransport: Send + Sync {
    fn run(
        &self,
        spawn: &SpawnConfig,
        args: Vec<String>,
        stdin: Option<&str>,
    ) -> Result<ProviderCommandOutput>;
}

#[derive(Default)]
pub struct ProviderCommandTransport;

impl LlmCommandTransport for ProviderCommandTransport {
    fn run(
        &self,
        spawn: &SpawnConfig,
        args: Vec<String>,
        stdin: Option<&str>,
    ) -> Result<ProviderCommandOutput> {
        ProviderCommandRunner::new(spawn.clone())?.run(args, stdin)
    }
}

impl ProviderCommandRunner {
    pub fn new(spawn: SpawnConfig) -> Result<Self> {
        spawn.validate()?;
        Ok(Self {
            spawn,
            environment: Vec::new(),
        })
    }

    pub(crate) fn with_env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.environment
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    pub fn run(&self, args: Vec<String>, stdin: Option<&str>) -> Result<ProviderCommandOutput> {
        self.run_with_cwd(args, stdin, None)
    }

    pub fn run_with_cwd(
        &self,
        args: Vec<String>,
        stdin: Option<&str>,
        cwd: Option<&Path>,
    ) -> Result<ProviderCommandOutput> {
        self.run_collect(args, stdin, cwd, None)
    }

    /// Cancels the subprocess when `control` expires or is cancelled mid-call,
    /// instead of only enforcing `SpawnConfig.timeout_ms`. CLI providers'
    /// `complete_controlled` path uses this so a caller that gives up
    /// actually kills the underlying CLI process promptly.
    pub fn run_cancellable(
        &self,
        args: Vec<String>,
        stdin: Option<&str>,
        control: &dyn ProviderCallControl,
    ) -> Result<ProviderCommandOutput> {
        self.run_with_cwd_cancellable(args, stdin, None, control)
    }

    pub fn run_with_cwd_cancellable(
        &self,
        args: Vec<String>,
        stdin: Option<&str>,
        cwd: Option<&Path>,
        control: &dyn ProviderCallControl,
    ) -> Result<ProviderCommandOutput> {
        self.run_collect(args, stdin, cwd, Some(control))
    }

    pub fn command(&self) -> &str {
        &self.spawn.command
    }

    pub fn run_stdout_lines(
        &self,
        args: Vec<String>,
        stdin: Option<&str>,
        on_line: &mut ProviderStdoutLineSink<'_>,
    ) -> Result<ProviderCommandOutput> {
        self.run_stdout_lines_with_cwd(args, stdin, None, on_line)
    }

    pub fn run_stdout_lines_with_cwd(
        &self,
        args: Vec<String>,
        stdin: Option<&str>,
        cwd: Option<&Path>,
        on_line: &mut ProviderStdoutLineSink<'_>,
    ) -> Result<ProviderCommandOutput> {
        let deadline = CommandDeadline::new(&self.spawn, None);
        let mut child = self.spawn_command(args, cwd)?;
        let stdout = spawn_line_reader(child.stdout.take().expect("piped provider stdout"));
        let stderr = read_pipe(child.stderr.take().expect("piped provider stderr"));
        write_request(&mut child, stdin, &deadline)?;
        let text = consume_stdout_lines(stdout, &deadline, on_line)?;
        let stderr = receive_pipe(&stderr, &deadline, "provider stderr")?;
        let status = wait_for_exit(&mut child, &deadline)?;
        collect_output(status, text.into_bytes(), stderr, &self.spawn)
    }

    fn run_collect(
        &self,
        args: Vec<String>,
        stdin: Option<&str>,
        cwd: Option<&Path>,
        control: Option<&dyn ProviderCallControl>,
    ) -> Result<ProviderCommandOutput> {
        let deadline = CommandDeadline::new(&self.spawn, control);
        deadline.remaining()?;
        let mut child = self.spawn_command(args, cwd)?;
        let stdout = read_pipe(child.stdout.take().expect("piped provider stdout"));
        let stderr = read_pipe(child.stderr.take().expect("piped provider stderr"));
        write_request(&mut child, stdin, &deadline)?;
        let stdout = receive_pipe(&stdout, &deadline, "provider stdout")?;
        let stderr = receive_pipe(&stderr, &deadline, "provider stderr")?;
        let status = wait_for_exit(&mut child, &deadline)?;
        collect_output(status, stdout, stderr, &self.spawn)
    }

    fn spawn_command(&self, args: Vec<String>, cwd: Option<&Path>) -> Result<SupervisedChild> {
        let mut command: Command = cli_command(&self.spawn.command, &self.environment);
        command.args(self.spawn.args.iter().chain(args.iter()));
        if let Some(cwd) = cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        SupervisedChild::spawn(command)
            .map_err(|source| command_io_error(&self.spawn, "provider command process", source))
    }
}

struct CommandDeadline<'a> {
    spawn: &'a SpawnConfig,
    started: Instant,
    control: Option<&'a dyn ProviderCallControl>,
}

impl<'a> CommandDeadline<'a> {
    fn new(spawn: &'a SpawnConfig, control: Option<&'a dyn ProviderCallControl>) -> Self {
        Self {
            spawn,
            started: Instant::now(),
            control,
        }
    }

    fn remaining(&self) -> Result<Duration> {
        if self.control.is_some_and(|control| control.is_cancelled()) {
            return Err(NeuralError::ProcessCancelled {
                command: self.spawn.display_command(),
            });
        }
        let mut remaining = self.spawn.timeout().saturating_sub(self.started.elapsed());
        if let Some(control) = self.control {
            remaining = remaining.min(control.remaining());
        }
        if remaining.is_zero() {
            return Err(NeuralError::ProcessTimeout {
                command: self.spawn.display_command(),
                timeout_ms: self.spawn.timeout_ms,
            });
        }
        Ok(remaining.min(Duration::from_millis(5)))
    }
}

fn command_io_error(spawn: &SpawnConfig, expected: &str, source: io::Error) -> NeuralError {
    NeuralError::Io {
        value: spawn.display_command(),
        expected: expected.into(),
        source,
    }
}

fn write_request(
    child: &mut SupervisedChild,
    input: Option<&str>,
    deadline: &CommandDeadline<'_>,
) -> Result<()> {
    let pipe = child.stdin.take().expect("piped provider stdin");
    let Some(input) = input else {
        return Ok(());
    };
    let writer = write_stdin(pipe, input.as_bytes().to_vec());
    // Receiving and dropping the returned pipe closes stdin, allowing EOF-driven CLIs to exit.
    drop(receive_pipe(&writer, deadline, "writable provider stdin")?);
    Ok(())
}

fn receive_pipe<T>(
    receiver: &mpsc::Receiver<io::Result<T>>,
    deadline: &CommandDeadline<'_>,
    expected: &str,
) -> Result<T> {
    await_pipe(
        receiver,
        &deadline.spawn.display_command(),
        expected,
        || deadline.remaining(),
    )
}

fn spawn_line_reader(stdout: std::process::ChildStdout) -> mpsc::Receiver<io::Result<String>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in io::BufReader::new(stdout).lines() {
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    receiver
}

fn consume_stdout_lines(
    receiver: mpsc::Receiver<io::Result<String>>,
    deadline: &CommandDeadline<'_>,
    on_line: &mut ProviderStdoutLineSink<'_>,
) -> Result<String> {
    let mut text = String::new();
    loop {
        match receiver.recv_timeout(deadline.remaining()?) {
            Ok(line) => {
                let line = line.map_err(|source| {
                    command_io_error(deadline.spawn, "provider stdout line", source)
                })?;
                text.push_str(&line);
                text.push('\n');
                on_line(line)?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(text),
        }
    }
}

fn wait_for_exit(
    child: &mut SupervisedChild,
    deadline: &CommandDeadline<'_>,
) -> Result<ExitStatus> {
    loop {
        let remaining = deadline.remaining()?;
        if let Some(status) = child
            .try_wait()
            .map_err(|source| command_io_error(deadline.spawn, "provider command status", source))?
        {
            return Ok(status);
        }
        thread::sleep(remaining);
    }
}

pub(crate) fn cli_spawn(config: &LlmProviderConfig) -> Result<SpawnConfig> {
    config
        .spawn
        .clone()
        .ok_or_else(|| NeuralError::MissingValue {
            value: config.provider_id.clone(),
            expected: "CLI provider spawn config".to_string(),
        })
}

pub(crate) fn model_args(model: &str) -> Vec<String> {
    let model = model.trim();
    if model.is_empty() {
        return Vec::new();
    }
    vec!["--model".to_string(), model.to_string()]
}

pub(crate) fn selected_model(config: &LlmProviderConfig, request: &LlmRequest) -> String {
    request
        .model_id()
        .unwrap_or(config.model.as_str())
        .to_string()
}

pub(crate) fn prompt_text(request: &LlmRequest) -> String {
    request
        .messages
        .iter()
        .map(|message| format!("{}: {}", message.role, message.content))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn replace_arg_value(args: &mut [String], flag: &str, value: &str) {
    if let Some(index) = args.iter().position(|arg| arg == flag) {
        args[index + 1] = value.to_string();
    }
}

pub(crate) fn response(
    config: &LlmProviderConfig,
    request: &LlmRequest,
    content: String,
    metadata: Value,
) -> LlmResponse {
    LlmResponse {
        provider_id: config.provider_id.clone(),
        model: selected_model(config, request),
        content,
        metadata,
    }
}

fn collect_output(
    status: ExitStatus,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    spawn: &SpawnConfig,
) -> Result<ProviderCommandOutput> {
    if status.success() {
        return Ok(ProviderCommandOutput {
            stdout: String::from_utf8_lossy(&stdout).to_string(),
            stderr: String::from_utf8_lossy(&stderr).to_string(),
        });
    }
    Err(NeuralError::ProcessFailed {
        command: spawn.display_command(),
        status: status.to_string(),
        diagnostics: ProcessFailureDiagnostics::from_streams(&stdout, &stderr),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const LARGE_OUTPUT_BYTES: usize = 200_000;

    fn shell_runner(timeout_ms: u64) -> ProviderCommandRunner {
        ProviderCommandRunner::new(SpawnConfig {
            command: "sh".to_string(),
            args: Vec::new(),
            timeout_ms,
        })
        .expect("shell spawn config is valid")
    }

    fn run_shell(command: &str, timeout_ms: u64) -> Result<ProviderCommandOutput> {
        shell_runner(timeout_ms).run(vec!["-c".to_string(), command.to_string()], None)
    }

    #[test]
    fn drains_large_stdout_before_waiting_for_exit() {
        let started_at = Instant::now();
        let output = run_shell("yes | head -c 200000", 5_000).expect("large stdout succeeds");

        assert_eq!(output.stdout.len(), LARGE_OUTPUT_BYTES);
        assert!(
            started_at.elapsed() < Duration::from_secs(2),
            "large stdout command exceeded the non-timeout threshold"
        );
    }

    #[test]
    fn drains_large_stderr_before_waiting_for_exit() {
        let started_at = Instant::now();
        let output = run_shell("yes | head -c 200000 >&2", 5_000).expect("large stderr succeeds");

        assert_eq!(output.stderr.len(), LARGE_OUTPUT_BYTES);
        assert!(
            started_at.elapsed() < Duration::from_secs(2),
            "large stderr command exceeded the non-timeout threshold"
        );
    }

    #[test]
    fn streams_stdout_while_draining_large_stderr() {
        let mut lines = Vec::new();
        let started_at = Instant::now();
        let output = shell_runner(5_000)
            .run_stdout_lines(
                vec![
                    "-c".to_string(),
                    "printf 'first\\nsecond\\n'; yes | head -c 200000 >&2".to_string(),
                ],
                None,
                &mut |line| {
                    lines.push(line);
                    Ok(())
                },
            )
            .expect("streaming command succeeds");

        assert_eq!(lines, ["first", "second"]);
        assert_eq!(output.stdout, "first\nsecond\n");
        assert_eq!(output.stderr.len(), LARGE_OUTPUT_BYTES);
        assert!(
            started_at.elapsed() < Duration::from_secs(2),
            "streaming command exceeded the non-timeout threshold"
        );
    }

    #[test]
    fn preserves_short_output_failures_and_timeouts() {
        let output =
            run_shell("printf stdout; printf stderr >&2", 5_000).expect("short command succeeds");
        assert_eq!(output.stdout, "stdout");
        assert_eq!(output.stderr, "stderr");

        let error =
            run_shell("printf failed >&2; exit 7", 5_000).expect_err("non-zero command fails");
        assert!(matches!(
            error,
            NeuralError::ProcessFailed {
                ref diagnostics,
                ..
            } if diagnostics.stderr() == "failed" && diagnostics.stdout().is_empty()
        ));

        let started_at = Instant::now();
        let error = run_shell("sleep 5", 50).expect_err("slow command times out");
        assert!(matches!(
            error,
            NeuralError::ProcessTimeout { timeout_ms: 50, .. }
        ));
        assert!(
            started_at.elapsed() < Duration::from_secs(2),
            "timed out command was not killed promptly"
        );
    }

    /// Regression for #88: the configured engine CLI reports `Not logged in ·
    /// Please run /login` as JSON on stdout and writes nothing to stderr, so a
    /// stderr-only failure recorded an empty reason.
    #[test]
    fn records_the_reason_a_failing_process_reports_on_stdout() {
        let error = run_shell(
            "printf '{\"error\":\"Not logged in - Please run /login\"}'; exit 1",
            5_000,
        )
        .expect_err("non-zero command fails");

        assert!(
            error
                .to_string()
                .contains("Not logged in - Please run /login"),
            "failure must carry the reason the process reported: {error}"
        );
    }

    #[test]
    fn bounds_captured_output_so_a_chatty_failure_stays_readable() {
        let error = run_shell("yes chatter | head -c 200000; exit 1", 5_000)
            .expect_err("non-zero command fails");

        assert!(
            error.to_string().len() < 8_192,
            "captured output must be bounded, got {} bytes",
            error.to_string().len()
        );
    }
    #[test]
    fn expired_control_classifies_child_as_timeout() {
        struct ExpiredControl;
        impl ProviderCallControl for ExpiredControl {
            fn remaining(&self) -> Duration {
                Duration::ZERO
            }
            fn is_cancelled(&self) -> bool {
                false
            }
        }

        let started_at = Instant::now();
        let error = shell_runner(30_000)
            .run_cancellable(
                vec!["-c".to_string(), "sleep 30".to_string()],
                None,
                &ExpiredControl,
            )
            .expect_err("expired control terminates the subprocess");
        assert!(
            matches!(error, NeuralError::ProcessTimeout { .. }),
            "expected ProcessTimeout, got {error:?}"
        );
        assert!(
            started_at.elapsed() < Duration::from_secs(5),
            "expired command was not killed promptly (elapsed {:?})",
            started_at.elapsed()
        );
    }
}

#[cfg(all(test, unix))]
mod deadline_regressions {
    use super::*;

    struct PipeHoldingCli {
        folder: tempfile::TempDir,
    }

    impl PipeHoldingCli {
        fn new() -> Self {
            Self {
                folder: tempfile::tempdir().unwrap(),
            }
        }

        fn runner(&self, script: &str) -> ProviderCommandRunner {
            ProviderCommandRunner::new(SpawnConfig {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "pipe-fixture".into(),
                    self.marker().to_string_lossy().into(),
                ],
                timeout_ms: 100,
            })
            .unwrap()
        }

        fn marker(&self) -> std::path::PathBuf {
            self.folder.path().join("started")
        }
    }

    struct CancelWhenStarted(std::path::PathBuf);
    impl ProviderCallControl for CancelWhenStarted {
        fn remaining(&self) -> Duration {
            Duration::from_secs(30)
        }
        fn is_cancelled(&self) -> bool {
            self.0.exists()
        }
    }

    #[test]
    fn timeout_reaps_parent_and_kills_descendants_holding_both_pipes() {
        let fixture = PipeHoldingCli::new();
        let script = "echo $$ > \"$1.parent\"; (sleep 0.5; printf leaked > \"$1\") & echo $! > \"$1.descendant\"; sleep 30";
        let started = Instant::now();
        let error = fixture.runner(script).run(Vec::new(), None).unwrap_err();
        assert!(matches!(error, NeuralError::ProcessTimeout { .. }));
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            fixture.marker().with_extension("descendant").exists(),
            "grandchild was never spawned"
        );
        let parent: i32 = std::fs::read_to_string(fixture.marker().with_extension("parent"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            unsafe { libc::kill(parent, 0) },
            -1,
            "direct child must be reaped"
        );
        thread::sleep(Duration::from_millis(600));
        assert!(
            !fixture.marker().exists(),
            "descendant survived timeout and wrote its marker"
        );
    }

    #[test]
    fn streaming_timeout_is_bounded_after_parent_exits_with_inherited_stdout() {
        let fixture = PipeHoldingCli::new();
        let started = Instant::now();
        let error = fixture
            .runner("sleep 30 & printf 'first\\n'; exit 0")
            .run_stdout_lines(Vec::new(), None, &mut |_| Ok(()))
            .unwrap_err();
        assert!(matches!(error, NeuralError::ProcessTimeout { .. }));
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn cancellation_does_not_join_readers_waiting_on_descendants() {
        let fixture = PipeHoldingCli::new();
        let mut runner = fixture.runner("sleep 30 & printf ready > \"$1\"; wait");
        runner.spawn.timeout_ms = 30_000;
        let started = Instant::now();
        let error = runner
            .run_cancellable(Vec::new(), None, &CancelWhenStarted(fixture.marker()))
            .unwrap_err();
        assert!(matches!(error, NeuralError::ProcessCancelled { .. }));
        assert!(
            fixture.marker().exists(),
            "cancellation must occur after child starts"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn a_blocked_stdin_write_obeys_the_same_command_timeout() {
        let fixture = PipeHoldingCli::new();
        let started = Instant::now();
        let error = fixture
            .runner("sleep 30")
            .run(Vec::new(), Some(&"x".repeat(2_000_000)))
            .unwrap_err();
        assert!(matches!(error, NeuralError::ProcessTimeout { .. }));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
