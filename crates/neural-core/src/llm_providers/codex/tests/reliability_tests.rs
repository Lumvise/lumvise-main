use super::*;
use std::os::unix::fs::PermissionsExt;

struct FakeCodexRuntime {
    directory: tempfile::TempDir,
}

#[derive(serde::Deserialize)]
struct RecordedProcess {
    pid: i32,
    home: PathBuf,
}

impl RecordedProcess {
    fn assert_reaped(&self) {
        assert!(
            !self.home.exists(),
            "isolated home retained: {}",
            self.home.display()
        );
        assert_eq!(
            unsafe { libc::kill(self.pid, 0) },
            -1,
            "process {} retained",
            self.pid
        );
    }

    fn assert_alive(&self) {
        assert!(self.home.is_dir());
        assert_eq!(
            unsafe { libc::kill(self.pid, 0) },
            0,
            "process {} evicted while in use",
            self.pid
        );
    }
}

impl FakeCodexRuntime {
    fn new(mode: &str) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("codex");
        std::fs::write(&executable, Self::script()).unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let fixture = Self { directory };
        fixture.set_mode(mode);
        fixture
    }

    fn set_mode(&self, mode: &str) {
        std::fs::write(self.directory.path().join("mode"), mode).unwrap();
    }

    fn provider(&self, timeout_ms: u64) -> CodexProvider {
        let mut config = test_config(String::new());
        let spawn = config.spawn.as_mut().unwrap();
        spawn.command = self.directory.path().join("codex").to_string_lossy().into();
        spawn.args = vec![self.directory.path().to_string_lossy().into()];
        spawn.timeout_ms = timeout_ms;
        CodexProvider::new(config, Arc::new(NoHttpClient)).unwrap()
    }

    fn processes(&self) -> Vec<RecordedProcess> {
        let path = self.directory.path().join("processes");
        std::fs::read_to_string(&path)
            .unwrap_or_else(|error| {
                panic!(
                    "{}: {error}; expected a started Codex child receipt",
                    path.display()
                )
            })
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn script() -> &'static str {
        r#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
root = pathlib.Path(sys.argv[1])
mode = (root / 'mode').read_text()
with (root / 'processes').open('a') as record:
    record.write(json.dumps({'pid': os.getpid(), 'home': os.environ['CODEX_HOME']}) + '\n')
if mode == 'hang':
    (root / 'hang-ready').touch()
    time.sleep(30)
if 'app-server' not in sys.argv:
    pathlib.Path(sys.argv[sys.argv.index('-o') + 1]).write_text('fresh hot session')
    sys.exit(0)
def send(message):
    print(json.dumps(message), flush=True)
thread_id = 'thread-' + str(os.getpid())
for line in sys.stdin:
    request = json.loads(line)
    method, identity = request.get('method'), request.get('id')
    if identity is None:
        continue
    if method == 'initialize':
        send({'id': identity, 'result': {}})
    elif method in ('thread/start', 'thread/resume'):
        send({'id': identity, 'result': {'thread': {'id': thread_id}}})
        if mode == 'stall-turn-write':
            (root / 'stdin-stalled').touch()
            time.sleep(30)
    elif method == 'turn/start':
        prompt = request['params']['input'][0]['text']
        if 'hold this turn' in prompt:
            (root / 'held').touch()
            while root.exists() and not (root / 'release').exists():
                time.sleep(0.005)
        send({'id': identity, 'result': {'turn': {'id': 'turn-1'}}})
        send({'method': 'turn/completed', 'params': {'threadId': thread_id, 'turnId': 'turn-1',
            'turn': {'id': 'turn-1', 'status': 'completed', 'items': [
                {'type': 'agentMessage', 'text': 'fixture app reply'}]}}})
"#
    }
}

struct CancelAfterCodexStarts(PathBuf);
impl ProviderCallControl for CancelAfterCodexStarts {
    fn remaining(&self) -> Duration {
        Duration::from_secs(30)
    }
    fn is_cancelled(&self) -> bool {
        std::fs::read_to_string(&self.0).is_ok_and(|record| record.ends_with('\n'))
    }
}

struct ShortCodexDeadline(Instant);
impl ProviderCallControl for ShortCodexDeadline {
    fn remaining(&self) -> Duration {
        self.0.saturating_duration_since(Instant::now())
    }
    fn is_cancelled(&self) -> bool {
        false
    }
}

struct DeadlineAfterCodexReady {
    marker: PathBuf,
    ready_at: std::sync::Mutex<Option<Instant>>,
    bootstrap_deadline: Instant,
}

impl DeadlineAfterCodexReady {
    fn new(marker: PathBuf) -> Self {
        Self {
            marker,
            ready_at: std::sync::Mutex::new(None),
            bootstrap_deadline: Instant::now() + Duration::from_secs(10),
        }
    }

    fn assert_completed_after_ready(&self) {
        let ready_at = self
            .ready_at
            .lock()
            .unwrap()
            .expect("Codex never reached the stalled boundary");
        assert!(ready_at.elapsed() < Duration::from_secs(2));
        assert!(
            self.marker.exists(),
            "child readiness marker was never published"
        );
    }
}

impl ProviderCallControl for DeadlineAfterCodexReady {
    fn remaining(&self) -> Duration {
        let mut ready_at = self.ready_at.lock().unwrap();
        if ready_at.is_none() && self.marker.exists() {
            *ready_at = Some(Instant::now());
        }
        let deadline = ready_at.map_or(self.bootstrap_deadline, |ready| {
            ready + Duration::from_millis(100)
        });
        deadline.saturating_duration_since(Instant::now())
    }

    fn is_cancelled(&self) -> bool {
        false
    }
}

fn hot_request() -> LlmRequest {
    let mut request = test_request();
    request.mcp_servers.clear();
    request
}

#[test]
fn hot_turn_timeout_cancellation_and_caller_deadline_discard_hung_session() {
    for category in ["timeout", "cancel", "caller-deadline"] {
        let fixture = FakeCodexRuntime::new("hang");
        // The provider-only budget includes interpreter bootstrap; the caller budget below
        // starts at readiness so load cannot turn a stalled-child proof into a spawn timeout.
        let provider = fixture.provider(if category == "timeout" { 5_000 } else { 30_000 });
        let cancel = CancelAfterCodexStarts(fixture.directory.path().join("processes"));
        let caller = DeadlineAfterCodexReady::new(fixture.directory.path().join("hang-ready"));
        let started = Instant::now();
        let result = match category {
            "cancel" => provider.complete_controlled(&hot_request(), &cancel),
            "caller-deadline" => provider.complete_controlled(&hot_request(), &caller),
            _ => provider.complete(&hot_request()),
        };
        assert!(started.elapsed() < Duration::from_secs(10));
        if category == "caller-deadline" {
            caller.assert_completed_after_ready();
        }
        if category == "cancel" {
            assert!(matches!(result, Err(NeuralError::ProcessCancelled { .. })));
        } else {
            assert!(
                matches!(result, Err(NeuralError::ProcessTimeout { .. })),
                "{result:?}"
            );
        }
        assert!(provider.hot_session.lock().unwrap().is_none());
        let processes = fixture.processes();
        assert_eq!(processes.len(), 1, "one hung Codex child must have started");
        // The fake is a shell child: its parent reaps it only on a normal exit.
        assert!(!processes[0].home.exists());
        fixture.set_mode("success");
        assert_eq!(
            provider.complete(&hot_request()).unwrap().content,
            "fresh hot session"
        );
        assert_eq!(
            fixture.processes().len(),
            2,
            "retry must create a new session"
        );
    }
}

#[test]
fn hot_session_mutex_wait_uses_the_waiting_callers_deadline() {
    let fixture = FakeCodexRuntime::new("success");
    let provider = Arc::new(fixture.provider(30_000));
    let held = provider.hot_session.lock().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let waiting = provider.clone();
    let waiter = std::thread::spawn(move || {
        let caller = ShortCodexDeadline(Instant::now() + Duration::from_millis(50));
        let _ = sender.send(waiting.complete_controlled(&hot_request(), &caller));
    });
    let result = receiver.recv_timeout(Duration::from_millis(500));
    drop(held);
    waiter.join().unwrap();
    assert!(matches!(
        result,
        Ok(Err(NeuralError::ProcessTimeout { .. }))
    ));
    assert!(!fixture.directory.path().join("processes").exists());
}

#[test]
fn one_shot_completions_and_streams_reap_server_and_remove_isolated_home() {
    let fixture = FakeCodexRuntime::new("success");
    let provider = fixture.provider(5_000);
    for (epoch, conversation) in [None, Some(""), Some(" \t ")].into_iter().enumerate() {
        let mut request = test_request();
        request.conversation_id = conversation.map(str::to_owned);
        request.mcp_servers[0].url = format!("http://127.0.0.1/mcp/{epoch}");
        assert_eq!(
            provider.complete(&request).unwrap().content,
            "fixture app reply"
        );
        assert!(provider.app_server_sessions.lock().unwrap().is_empty());
        for process in fixture.processes() {
            process.assert_reaped();
        }
    }
    let events = provider
        .stream(&test_request(), StreamControl::unbounded())
        .unwrap();
    assert!(events.contains(&LlmStreamEvent::FinalText {
        text: "fixture app reply".into()
    }));
    assert!(provider.app_server_sessions.lock().unwrap().is_empty());
    assert_eq!(fixture.processes().len(), 4);
    for process in fixture.processes() {
        process.assert_reaped();
    }
}

#[test]
fn stalled_app_server_stdin_is_supervised_and_one_shot_failure_cleans_up() {
    let fixture = FakeCodexRuntime::new("stall-turn-write");
    let provider = fixture.provider(30_000);
    let caller = DeadlineAfterCodexReady::new(fixture.directory.path().join("stdin-stalled"));
    let mut request = test_request();
    request.messages[0].content = "x".repeat(2_000_000);
    let result = provider.complete_controlled(&request, &caller);
    assert!(
        matches!(result, Err(NeuralError::ProcessTimeout { .. })),
        "{result:?}"
    );
    caller.assert_completed_after_ready();
    assert!(provider.app_server_sessions.lock().unwrap().is_empty());
    let processes = fixture.processes();
    assert_eq!(
        processes.len(),
        1,
        "one stalled Codex child must have started"
    );
    for process in processes {
        process.assert_reaped();
    }
}

fn conversation_request(id: &str) -> LlmRequest {
    let mut request = test_request();
    request.conversation_id = Some(id.into());
    request
}

#[test]
fn persistent_servers_reuse_conversations_and_evict_least_recently_used_idle_process() {
    let fixture = FakeCodexRuntime::new("success");
    let provider = fixture.provider(5_000);
    for index in 0..8 {
        provider
            .complete(&conversation_request(&index.to_string()))
            .unwrap();
    }
    provider.complete(&conversation_request("0")).unwrap();
    assert_eq!(
        fixture.processes().len(),
        8,
        "conversation must reuse its server"
    );
    provider.complete(&conversation_request("8")).unwrap();
    let processes = fixture.processes();
    assert_eq!(provider.app_server_sessions.lock().unwrap().len(), 8);
    processes[0].assert_alive();
    processes[1].assert_reaped();
    processes[8].assert_alive();
    drop(provider);
    for process in processes {
        process.assert_reaped();
    }
}

#[test]
fn idle_eviction_preserves_active_conversation_and_prunes_after_it_finishes() {
    let fixture = FakeCodexRuntime::new("success");
    let provider = Arc::new(fixture.provider(10_000));
    let active = provider.clone();
    let thread = std::thread::spawn(move || {
        let mut request = conversation_request("active");
        request.messages[0].content = "hold this turn".into();
        active.complete(&request).unwrap()
    });
    let limit = Instant::now() + Duration::from_secs(3);
    while !fixture.directory.path().join("held").exists() && Instant::now() < limit {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(fixture.directory.path().join("held").exists());
    for index in 0..8 {
        provider
            .complete(&conversation_request(&index.to_string()))
            .unwrap();
    }
    assert_eq!(
        provider.app_server_sessions.lock().unwrap().len(),
        9,
        "active slot must not count as idle"
    );
    fixture.processes()[0].assert_alive();
    std::fs::write(fixture.directory.path().join("release"), "").unwrap();
    assert_eq!(thread.join().unwrap().content, "fixture app reply");
    assert_eq!(provider.app_server_sessions.lock().unwrap().len(), 8);
    let processes = fixture.processes();
    processes[0].assert_alive();
    processes[1].assert_reaped();
    drop(provider);
    for process in processes {
        process.assert_reaped();
    }
}
