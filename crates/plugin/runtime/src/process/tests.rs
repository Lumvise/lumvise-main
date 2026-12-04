use super::*;
use lumvise_plugin_protocol::ProtocolVersion;
use std::io::Cursor;

fn invoke_message(invocation_id: &str) -> WireMessage {
    WireMessage {
        protocol: CURRENT_PROTOCOL_VERSION,
        body: MessageBody::HostInvoke {
            session_id: "session".into(),
            invocation_id: invocation_id.into(),
            capability_id: "capability".into(),
            input: Value::Null,
        },
    }
}

#[test]
fn frame_encoding_precedes_poisoned_writer_lock() {
    let writer = Mutex::new(Vec::<u8>::new());
    let _ = std::panic::catch_unwind(|| {
        let _guard = writer.lock().expect("writer lock");
        panic!("poison writer");
    });
    let invalid = WireMessage {
        protocol: ProtocolVersion::new(0, 0),
        body: MessageBody::HostShutdown {
            session_id: "session".into(),
            reason: None,
        },
    };
    assert!(matches!(
        encode_then_write(&writer, &invalid),
        Err(FrameWriteError::Encode(_))
    ));
}

#[test]
fn concurrent_encoded_frames_remain_decodable() {
    let writer = Arc::new(Mutex::new(Vec::<u8>::new()));
    let handles = (0..16)
        .map(|index| {
            let writer = Arc::clone(&writer);
            std::thread::spawn(move || {
                encode_then_write(writer.as_ref(), &invoke_message(&format!("invoke-{index}")))
                    .expect("write encoded frame");
            })
        })
        .collect::<Vec<_>>();
    for handle in handles {
        handle.join().expect("frame writer thread");
    }
    let bytes = writer.lock().expect("writer bytes").clone();
    let mut reader = Cursor::new(bytes);
    let mut ids = Vec::new();
    for _ in 0..16 {
        let message = FrameCodec::default()
            .read_from(&mut reader)
            .expect("decode concurrent frame");
        let MessageBody::HostInvoke { invocation_id, .. } = message.body else {
            panic!("expected invoke frame");
        };
        ids.push(invocation_id);
    }
    ids.sort();
    let mut expected = (0..16)
        .map(|index| format!("invoke-{index}"))
        .collect::<Vec<_>>();
    expected.sort();
    assert_eq!(ids, expected);
}

#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn stalled_plugin_stdin_obeys_deadline_and_cancellation_without_blocking_executor() {
    use crate::PluginInvocationClass::Foreground;
    for cancel in [false, true] {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "sleep 30"]);
        let shell = Path::new("/bin/sh");
        let process = PluginProcess::spawn(command, shell, "stalled", "session".into()).unwrap();
        let mut config = PluginRuntimeConfig::default()
            .with_controlled_test_deadline(Duration::from_millis(150));
        config.shutdown_grace = Duration::from_millis(50);
        let expires = Instant::now() + Duration::from_secs(5);
        let context = PluginInvocationContext::new("request", "owner", Foreground, expires);
        let cancellation = context.cancellation();
        let writer = Arc::clone(&process.stdin);
        let trigger = cancel.then(|| {
            thread::spawn(move || {
                let limit = Instant::now() + Duration::from_secs(1);
                while writer.try_lock().is_ok() && Instant::now() < limit {
                    thread::sleep(EXIT_STATUS_POLL);
                }
                assert!(Instant::now() < limit, "request never blocked on stdin");
                cancellation.cancel();
            })
        });
        let system = PluginSystem::new(config.clone());
        let declared = HashMap::new();
        let access = InvocationAccess {
            declared_host_capabilities: &declared,
            broker: Arc::new(crate::DenyAllHostCapabilityBroker),
            plugin_system: &system,
            context: &context,
        };
        let started = Instant::now();
        let input = Value::String("x".repeat(2_000_000));
        let result = process
            .invoke_async("stalled", "invoke", "echo", input, &config, access)
            .await;
        if let Some(trigger) = trigger {
            trigger.join().unwrap();
        }
        assert!(started.elapsed() < Duration::from_secs(1));
        assert!(
            matches!(
                (&result, cancel),
                (Err(PluginRuntimeError::InvocationCancelled { .. }), true)
                    | (Err(PluginRuntimeError::InvocationTimeout { .. }), false)
            ),
            "{result:?}"
        );
        assert!(process.in_flight.lock().unwrap().is_empty());
        assert!(process.child.lock().unwrap().try_wait().unwrap().is_some());
    }
}
