use super::*;

#[test]
fn first_tool_after_restart_recovers_explicit_and_implicit_projects_before_dispatch() {
    for explicit in [true, false] {
        assert_first_tool_recovers_binding(explicit);
    }
}

fn assert_first_tool_recovers_binding(explicit: bool) {
    let workspace = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let first = FakeBridge::start(vec![
        BridgeResponse::RegistryAck,
        BridgeResponse::RegistryAck,
    ]);
    let (server, owner) = server_for_bridge_config(&first.base_url, runtime.path(), |config| {
        let root = workspace.path().to_string_lossy();
        if explicit {
            config.with_project_root(root)
        } else {
            config.with_default_project_root(root)
        }
    });
    initialize_presence(&server);
    let original = first.finish();
    drop(owner);
    let restarted = FakeBridge::start(restarted_responses());
    let _owner = ready_bridge_owner(&restarted.base_url, runtime.path());
    // No timer, sleep or repeated set_current_project between restart and tools/call.
    invoke_immediately_after_restart(&server, workspace.path(), explicit);
    drop(server);
    assert_recovered_before_dispatch(original, restarted.finish(), workspace.path());
}

fn restarted_responses() -> Vec<BridgeResponse> {
    let invoked = AppBridgeInvocationResponseV3 {
        protocol_major: APP_BRIDGE_PROTOCOL_MAJOR,
        request_id: "after-restart".into(),
        status: AppBridgeInvocationStatusV3::Completed as i32,
        output_json: br#"{"recovered":true}"#.to_vec(),
        message: String::new(),
        retryable: false,
    };
    vec![
        BridgeResponse::RegistryAck,
        BridgeResponse::RegistryAck,
        BridgeResponse::Json(plugin_surface()),
        BridgeResponse::Protobuf(invoked.encode_to_vec()),
        BridgeResponse::RegistryAck,
    ]
}

fn invoke_immediately_after_restart(
    server: &lumvise_mcp_core::LumviseMcpServer,
    root: &Path,
    explicit: bool,
) {
    let arguments = if explicit {
        json!({"input":{"value":7}})
    } else {
        json!({"input":{"value":7,"project_root":root}})
    };
    let reply = response_value(
        server,
        json!({"jsonrpc":"2.0","id":"after-restart","method":"tools/call",
        "params":{"name":"app_plugin.plugin.example.run","arguments":arguments}}),
    );
    assert!(reply.get("error").is_none(), "{reply}");
    let output: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(output, json!({"recovered":true}));
}

fn assert_recovered_before_dispatch(
    original: Vec<BridgeRequest>,
    recovered: Vec<BridgeRequest>,
    root: &Path,
) {
    assert_eq!(original.len(), 2);
    assert_eq!(recovered.len(), 5);
    let registration: Value = serde_json::from_slice(&recovered[0].body).unwrap();
    let ready: Value = serde_json::from_slice(&recovered[1].body).unwrap();
    let previous: Value = serde_json::from_slice(&original[0].body).unwrap();
    assert!(
        recovered[0]
            .request_line
            .starts_with("POST /api/mcp/register?")
    );
    assert_eq!(registration["instance_id"], previous["instance_id"]);
    assert_eq!(registration["project_root"], json!(root));
    assert_eq!(ready["status"], "ready");
    let invocation = AppBridgeInvocationRequestV3::decode(recovered[3].body.as_slice()).unwrap();
    assert_eq!(
        invocation.connector_connection_id.as_deref(),
        registration["instance_id"].as_str()
    );
    assert!(
        recovered[3]
            .request_line
            .starts_with("POST /api/mcp/plugins/invoke-v3?")
    );
}
