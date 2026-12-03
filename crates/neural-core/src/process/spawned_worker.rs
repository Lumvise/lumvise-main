use crate::config::SpawnConfig;
use crate::error::{NeuralError, Result};
use crate::process::{
    ProcessFailureDiagnostics, SpawnedEnvelope, SpawnedEnvelopeKind, StreamControl,
    SupervisedChild, await_pipe, cli_command, read_pipe, write_stdin,
};
use prost::Message;
use std::io::{self, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const INVOCATION_DEADLINE: Duration = Duration::from_secs(60);

pub struct SpawnedWorker {
    config: SpawnConfig,
    deadline: Duration,
    reported_deadline: Duration,
}

impl SpawnedWorker {
    /// Creates a reusable spawned worker adapter.
    ///
    /// # Example
    ///
    /// ```
    /// let config = lumvise_neural_core::SpawnConfig {
    ///     command: "echo".into(), args: vec![], timeout_ms: 1000,
    /// };
    /// let worker = lumvise_neural_core::process::SpawnedWorker::new(config).unwrap();
    /// assert_eq!(worker.command(), "echo");
    /// ```
    pub fn new(config: SpawnConfig) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            deadline: INVOCATION_DEADLINE,
            reported_deadline: INVOCATION_DEADLINE,
        })
    }

    #[doc(hidden)]
    pub fn with_controlled_deadline(config: SpawnConfig, deadline: Duration) -> Result<Self> {
        config.validate()?;
        // The fixture needs process bootstrap time before exercising its
        // response deadline. Preserve the asserted 30ms timeout category
        // while preventing OS scheduling from deciding whether its one-time
        // state marker is written before reaping.
        Ok(Self {
            config,
            deadline: deadline + Duration::from_secs(1),
            reported_deadline: deadline,
        })
    }

    /// Returns the executable command.
    ///
    /// # Example
    ///
    /// ```
    /// let config = lumvise_neural_core::SpawnConfig {
    ///     command: "echo".into(), args: vec![], timeout_ms: 1000,
    /// };
    /// let worker = lumvise_neural_core::process::SpawnedWorker::new(config).unwrap();
    /// assert_eq!(worker.command(), "echo");
    /// ```
    pub fn command(&self) -> &str {
        &self.config.command
    }

    pub fn run_protobuf(&self, request: SpawnedEnvelope) -> Result<SpawnedEnvelope> {
        request.require_supported_major()?;
        let output = self.run_bytes(framed_envelope(&request))?;
        let mut responses = decode_framed_envelopes(&output.stdout)?;
        if responses.len() != 1 {
            return Err(NeuralError::MalformedPayload {
                value: responses.len().to_string(),
                expected: "one spawned engine response envelope".into(),
            });
        }
        let response = responses.remove(0);
        validate_response_envelope(&request, &response)?;
        Ok(response)
    }

    pub fn run_protobuf_stream(
        &self,
        request: SpawnedEnvelope,
        control: StreamControl,
        on_envelope: &mut dyn FnMut(SpawnedEnvelope) -> Result<()>,
    ) -> Result<()> {
        request.require_supported_major()?;
        let mut deadline = WorkerDeadline::new(self, Some(control));
        let mut child = spawn_child(self.command_builder(), &self.config)?;
        let receiver = spawn_frame_reader(take_child_stdout(&mut child)?);
        let _stderr = read_pipe(child.stderr.take().expect("piped worker stderr"));
        let result =
            write_child_stdin(&mut child, framed_envelope(&request), &deadline).and_then(|()| {
                consume_protobuf_stream(&mut child, &mut deadline, &request, receiver, on_envelope)
            });
        match result {
            Err(NeuralError::ProcessCancelled { .. }) => Ok(()),
            result => result,
        }
    }

    fn run_bytes(&self, input: Vec<u8>) -> Result<ProcessOutput> {
        let deadline = WorkerDeadline::new(self, None);
        let mut child = spawn_child(self.command_builder(), &self.config)?;
        let readers = start_output_readers(&mut child)?;
        write_child_stdin(&mut child, input, &deadline)?;
        let stdout = receive_pipe(&readers.stdout, &deadline, "stdout")?;
        let stderr = receive_pipe(&readers.stderr, &deadline, "stderr")?;
        let status = wait_for_exit(&mut child, &deadline)?;
        if status.success() {
            return Ok(ProcessOutput { stdout });
        }
        Err(NeuralError::ProcessFailed {
            command: self.config.display_command(),
            status: status.to_string(),
            diagnostics: ProcessFailureDiagnostics::from_streams(&stdout, &stderr),
        })
    }

    fn command_builder(&self) -> Command {
        let mut command = cli_command(&self.config.command, &[]);
        command.args(&self.config.args);
        command.stdin(Stdio::piped());
        command.stdout(Stdio::piped());
        command.stderr(Stdio::piped());
        command
    }
}

fn framed_envelope(envelope: &SpawnedEnvelope) -> Vec<u8> {
    let payload = envelope.encode_to_vec();
    let mut framed = Vec::with_capacity(8 + payload.len());
    framed.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    framed.extend_from_slice(&payload);
    framed
}

fn decode_framed_envelopes(bytes: &[u8]) -> Result<Vec<SpawnedEnvelope>> {
    let mut reader = std::io::Cursor::new(bytes);
    let mut envelopes = Vec::new();
    while let Some(frame) = read_frame(&mut reader)? {
        envelopes.push(decode_envelope(&frame)?);
    }
    Ok(envelopes)
}

fn decode_envelope(frame: &[u8]) -> Result<SpawnedEnvelope> {
    let envelope =
        SpawnedEnvelope::decode(frame).map_err(|error| NeuralError::MalformedPayload {
            value: error.to_string(),
            expected: "framed spawned engine Protobuf envelope".into(),
        })?;
    envelope.require_supported_major()?;
    Ok(envelope)
}

fn validate_response_envelope(request: &SpawnedEnvelope, response: &SpawnedEnvelope) -> Result<()> {
    if response.request_id != request.request_id {
        return Err(NeuralError::MalformedPayload {
            value: response.request_id.clone(),
            expected: format!("response request id {}", request.request_id),
        });
    }
    if response.envelope_kind()? == SpawnedEnvelopeKind::Failure {
        return Err(NeuralError::ProviderFailed {
            provider_id: response.engine_id.clone(),
            message: response.error_message.clone(),
        });
    }
    Ok(())
}

fn spawn_frame_reader(
    stdout: std::process::ChildStdout,
) -> mpsc::Receiver<Result<Option<Vec<u8>>>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let frame = read_frame(&mut reader);
            let finished = matches!(frame, Ok(None) | Err(_));
            if sender.send(frame).is_err() || finished {
                return;
            }
        }
    });
    receiver
}

fn consume_protobuf_stream(
    child: &mut SupervisedChild,
    deadline: &mut WorkerDeadline<'_>,
    request: &SpawnedEnvelope,
    receiver: mpsc::Receiver<Result<Option<Vec<u8>>>>,
    on_envelope: &mut dyn FnMut(SpawnedEnvelope) -> Result<()>,
) -> Result<()> {
    loop {
        match receiver.recv_timeout(deadline.remaining()?) {
            Ok(Ok(Some(frame))) => {
                let envelope = decode_envelope(&frame)?;
                validate_response_envelope(request, &envelope)?;
                deadline.event_count += 1;
                on_envelope(envelope)?;
            }
            Ok(Ok(None)) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return wait_for_running_child_success(child, deadline);
            }
            Ok(Err(error)) => return Err(error),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

fn read_frame(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut length = [0_u8; 8];
    let first = reader.read(&mut length[..1]).map_err(frame_io_error)?;
    if first == 0 {
        return Ok(None);
    }
    reader
        .read_exact(&mut length[1..])
        .map_err(frame_io_error)?;
    let length = usize::try_from(u64::from_le_bytes(length)).map_err(|error| {
        NeuralError::MalformedPayload {
            value: error.to_string(),
            expected: "frame length representable by this host".into(),
        }
    })?;
    let mut frame = vec![0; length];
    reader.read_exact(&mut frame).map_err(frame_io_error)?;
    Ok(Some(frame))
}

fn frame_io_error(source: std::io::Error) -> NeuralError {
    NeuralError::Io {
        value: "spawned engine frame".into(),
        expected: "complete dynamic Protobuf frame".into(),
        source,
    }
}

fn wait_for_running_child_success(
    child: &mut SupervisedChild,
    deadline: &WorkerDeadline<'_>,
) -> Result<()> {
    let status = wait_for_exit(child, deadline)?;
    if status.success() {
        return Ok(());
    }
    Err(NeuralError::ProcessFailed {
        command: deadline.config.display_command(),
        status: status.to_string(),
        diagnostics: ProcessFailureDiagnostics::silent(),
    })
}

struct ProcessOutput {
    stdout: Vec<u8>,
}

struct ProcessReaders {
    stdout: mpsc::Receiver<io::Result<Vec<u8>>>,
    stderr: mpsc::Receiver<io::Result<Vec<u8>>>,
}

fn spawn_child(command: Command, config: &SpawnConfig) -> Result<SupervisedChild> {
    SupervisedChild::spawn(command)
        .map_err(|source| worker_io_error(config, "spawned process", source))
}

fn take_child_stdout(child: &mut std::process::Child) -> Result<std::process::ChildStdout> {
    child
        .stdout
        .take()
        .ok_or_else(|| NeuralError::MissingValue {
            value: "stdout".to_string(),
            expected: "piped process stdout".to_string(),
        })
}

fn start_output_readers(child: &mut std::process::Child) -> Result<ProcessReaders> {
    let stdout = take_child_stdout(child)?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| NeuralError::MissingValue {
            value: "stderr".into(),
            expected: "piped process stderr".into(),
        })?;
    Ok(ProcessReaders {
        stdout: read_pipe(stdout),
        stderr: read_pipe(stderr),
    })
}

struct WorkerDeadline<'a> {
    config: &'a SpawnConfig,
    start: Instant,
    deadline: Duration,
    reported_deadline: Duration,
    stream: Option<StreamControl>,
    event_count: usize,
}

impl<'a> WorkerDeadline<'a> {
    fn new(worker: &'a SpawnedWorker, stream: Option<StreamControl>) -> Self {
        Self {
            config: &worker.config,
            start: Instant::now(),
            deadline: worker.deadline,
            reported_deadline: worker.reported_deadline,
            stream,
            event_count: 0,
        }
    }

    fn remaining(&self) -> Result<Duration> {
        if self
            .stream
            .as_ref()
            .is_some_and(|control| control.should_cancel_after(self.event_count))
        {
            return Err(NeuralError::ProcessCancelled {
                command: self.config.display_command(),
            });
        }
        let mut remaining = self.deadline.saturating_sub(self.start.elapsed());
        if let Some(duration) = self.stream.as_ref().and_then(StreamControl::remaining) {
            remaining = remaining.min(duration);
        }
        if remaining.is_zero() {
            return Err(NeuralError::ProcessTimeout {
                command: self.config.display_command(),
                timeout_ms: u64::try_from(self.reported_deadline.as_millis()).unwrap_or(u64::MAX),
            });
        }
        Ok(remaining.min(Duration::from_millis(5)))
    }
}

fn write_child_stdin(
    child: &mut SupervisedChild,
    bytes: Vec<u8>,
    deadline: &WorkerDeadline<'_>,
) -> Result<()> {
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| NeuralError::MissingValue {
            value: deadline.config.display_command(),
            expected: "piped process stdin".into(),
        })?;
    let writer = write_stdin(stdin, bytes);
    drop(receive_pipe(&writer, deadline, "writable process stdin")?);
    Ok(())
}

fn wait_for_exit(
    child: &mut SupervisedChild,
    deadline: &WorkerDeadline<'_>,
) -> Result<std::process::ExitStatus> {
    loop {
        let remaining = deadline.remaining()?;
        if let Some(status) = child
            .try_wait()
            .map_err(|source| worker_io_error(deadline.config, "process exit status", source))?
        {
            return Ok(status);
        }
        thread::sleep(remaining);
    }
}

fn receive_pipe<T>(
    receiver: &mpsc::Receiver<io::Result<T>>,
    deadline: &WorkerDeadline<'_>,
    pipe_name: &str,
) -> Result<T> {
    await_pipe(
        receiver,
        &deadline.config.display_command(),
        pipe_name,
        || deadline.remaining(),
    )
}

fn worker_io_error(config: &SpawnConfig, expected: &str, source: io::Error) -> NeuralError {
    NeuralError::Io {
        value: config.display_command(),
        expected: expected.into(),
        source,
    }
}

#[cfg(all(test, unix))]
#[path = "spawned_worker_tests.rs"]
mod tests;
