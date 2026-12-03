use super::*;
use crate::process::SpawnedOperation;

struct FakePipeWorker {
    directory: tempfile::TempDir,
}

impl FakePipeWorker {
    fn new() -> Self {
        Self {
            directory: tempfile::tempdir().unwrap(),
        }
    }

    fn worker(&self, script: &str, deadline: Duration) -> SpawnedWorker {
        SpawnedWorker {
            config: SpawnConfig {
                command: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    script.into(),
                    "worker-fixture".into(),
                    self.directory.path().to_string_lossy().into(),
                ],
                timeout_ms: 60_000,
            },
            deadline,
            reported_deadline: deadline,
        }
    }

    fn response(&self) {
        let mut response = SpawnedEnvelope::request(SpawnedOperation::LlmComplete, "duplex");
        response.kind = SpawnedEnvelopeKind::Complete as i32;
        response.text = "independent answer".into();
        response.binary = vec![42; 2_000_000];
        std::fs::write(
            self.directory.path().join("response"),
            framed_envelope(&response),
        )
        .unwrap();
    }
}

fn large_request() -> SpawnedEnvelope {
    let mut request = SpawnedEnvelope::request(SpawnedOperation::LlmComplete, "duplex");
    request.binary = vec![17; 2_000_000];
    request
}

#[test]
fn stalled_stdin_times_out_for_complete_and_streaming_workers() {
    for streaming in [false, true] {
        let fixture = FakePipeWorker::new();
        let worker = fixture.worker("echo $$ > \"$1/pid\"; sleep 30", Duration::from_millis(150));
        let started = Instant::now();
        let result = if streaming {
            worker.run_protobuf_stream(large_request(), StreamControl::unbounded(), &mut |_| {
                panic!("stalled worker cannot reply")
            })
        } else {
            worker.run_protobuf(large_request()).map(|_| ())
        };
        assert!(
            matches!(
                result,
                Err(NeuralError::ProcessTimeout {
                    timeout_ms: 150,
                    ..
                })
            ),
            "{result:?}"
        );
        assert!(started.elapsed() < Duration::from_secs(1));
        let pid: i32 = std::fs::read_to_string(fixture.directory.path().join("pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert_eq!(
            unsafe { libc::kill(pid, 0) },
            -1,
            "worker must be reaped before return"
        );
    }
}

#[test]
fn large_duplex_payloads_drain_stdout_and_stderr_before_stdin_finishes() {
    for streaming in [false, true] {
        let fixture = FakePipeWorker::new();
        fixture.response();
        let script = "head -c 2000000 /dev/zero >&2; cat \"$1/response\"; cat > \"$1/request\"";
        let worker = fixture.worker(script, Duration::from_secs(5));
        let started = Instant::now();
        let mut replies = Vec::new();
        if streaming {
            worker
                .run_protobuf_stream(large_request(), StreamControl::unbounded(), &mut |reply| {
                    replies.push(reply);
                    Ok(())
                })
                .unwrap();
        } else {
            replies.push(worker.run_protobuf(large_request()).unwrap());
        }
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].text, "independent answer");
        assert_eq!(replies[0].binary.len(), 2_000_000);
        let captured = std::fs::read(fixture.directory.path().join("request")).unwrap();
        assert_eq!(
            decode_framed_envelopes(&captured).unwrap(),
            vec![large_request()]
        );
    }
}

#[test]
fn streaming_eof_does_not_remove_the_deadline_while_child_stays_alive() {
    let fixture = FakePipeWorker::new();
    let worker = fixture.worker(
        "cat >/dev/null; exec 1>&-; sleep 30",
        Duration::from_millis(100),
    );
    let started = Instant::now();
    let result =
        worker.run_protobuf_stream(large_request(), StreamControl::unbounded(), &mut |_| Ok(()));
    assert!(matches!(result, Err(NeuralError::ProcessTimeout { .. })));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn streaming_cancellation_interrupts_a_blocked_stdin_writer() {
    let fixture = FakePipeWorker::new();
    let marker = fixture.directory.path().join("started");
    let worker = fixture.worker("touch \"$1/started\"; sleep 30", Duration::from_secs(5));
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let signal = cancelled.clone();
    let trigger = thread::spawn(move || {
        let limit = Instant::now() + Duration::from_secs(2);
        while !marker.exists() && Instant::now() < limit {
            thread::sleep(Duration::from_millis(5));
        }
        assert!(marker.exists(), "worker never started");
        signal.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let started = Instant::now();
    worker
        .run_protobuf_stream(
            large_request(),
            StreamControl::unbounded().with_cancel_flag(cancelled),
            &mut |_| panic!("no response"),
        )
        .unwrap();
    trigger.join().unwrap();
    assert!(started.elapsed() < Duration::from_secs(1));
}
