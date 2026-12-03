use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

struct ScopedCatalogBridge {
    base_url: String,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ScopedCatalogBridge {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::clone(&stop);
        let worker = thread::spawn(move || Self::serve(listener, shutdown));
        Self {
            base_url,
            stop,
            worker: Some(worker),
        }
    }

    fn serve(listener: TcpListener, stop: Arc<AtomicBool>) {
        while !stop.load(Ordering::Acquire) {
            let Ok((mut stream, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(5));
                continue;
            };
            // macOS inherits the nonblocking listener mode; request parsing waits for bytes.
            stream.set_nonblocking(false).unwrap();
            let request = read_request(&stream);
            write_response(&mut stream, Self::response(&request));
        }
    }

    fn response(request: &BridgeRequest) -> BridgeResponse {
        if request.request_line.starts_with("POST ") {
            let invocation = AppBridgeInvocationRequestV3::decode(request.body.as_slice()).unwrap();
            return Self::invoke(invocation);
        }
        let scoped = request.request_line.contains("/scoped-surface?");
        let mut surface = knowledge_surface(scoped);
        let assistant = if scoped {
            assistant_scoped_surface()
        } else {
            assistant_plugin_surface()
        };
        surface["capabilities"].as_array_mut().unwrap().extend(
            assistant["capabilities"]
                .as_array()
                .unwrap()
                .iter()
                .cloned(),
        );
        BridgeResponse::Json(surface)
    }

    fn invoke(invocation: AppBridgeInvocationRequestV3) -> BridgeResponse {
        let output = if invocation.capability_id == "start_assistant_session" {
            json!({"state":{"session_id":"catalog-session","session_epoch":1},
                "active_tools":["assistant.respond","assistant.await_turn","assistant.finish"]})
        } else {
            assert_eq!(invocation.plugin_id, "builtin.knowledge");
            assert!(
                knowledge_exports()
                    .iter()
                    .any(|export| export["kind"] == "mcp_tool"
                        && export["id"] == invocation.capability_id)
            );
            json!({"capability_id":invocation.capability_id})
        };
        BridgeResponse::Protobuf(
            AppBridgeInvocationResponseV3 {
                protocol_major: APP_BRIDGE_PROTOCOL_MAJOR,
                request_id: invocation.request_id,
                status: AppBridgeInvocationStatusV3::Completed as i32,
                output_json: serde_json::to_vec(&output).unwrap(),
                message: String::new(),
                retryable: false,
            }
            .encode_to_vec(),
        )
    }
}

impl Drop for ScopedCatalogBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let outcome = self.worker.take().unwrap().join();
        if !thread::panicking() {
            outcome.unwrap();
        }
    }
}

fn knowledge_exports() -> Vec<Value> {
    let manifest: Value = serde_json::from_str(include_str!(
        "../../../plugin/builtins/knowledge/lumvise-plugin-manifest.json"
    ))
    .unwrap();
    manifest["exports"].as_array().unwrap().clone()
}

fn knowledge_surface(scoped: bool) -> Value {
    let kind = if scoped {
        "scoped_mcp_tool"
    } else {
        "mcp_tool"
    };
    let capabilities: Vec<Value> = knowledge_exports().into_iter()
        .filter(|export| export["kind"] == kind)
        .map(|export| {
            let id = export["id"].as_str().unwrap();
            json!({"plugin_id":"builtin.knowledge", "capability_id":id,
                "dynamic_tool_name":if scoped { id.to_owned() } else { format!("app_plugin.builtin.knowledge.{id}") },
                "input_schema":export["input_schema"], "availability":"ready"})
        }).collect();
    json!({"generation":"knowledge-catalog", "capabilities":capabilities})
}

#[test]
fn regular_catalog_excludes_assistant_scoped_exports_and_resolves_every_listed_tool() {
    let bridge = ScopedCatalogBridge::start();
    let root = tempfile::tempdir().unwrap();
    let (server, _owner) = server_for_bridge(&bridge.base_url, root.path());
    initialize_presence(&server);
    let catalog = response_value(
        &server,
        json!({"jsonrpc":"2.0", "id":"list", "method":"tools/list"}),
    );
    let tools = catalog["result"]["tools"].as_array().unwrap();
    let scoped_names: Vec<Value> = knowledge_surface(true)["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["dynamic_tool_name"].clone())
        .collect();
    assert!(
        tools
            .iter()
            .all(|tool| !scoped_names.contains(&tool["name"])
                && !tool["name"].as_str().unwrap().starts_with("assistant.")),
        "regular tools/list advertised assistant_session exports: {catalog}"
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "app_plugin.builtin.knowledge.search_knowledge")
    );
    assert_listed_tools_resolve(&server, tools);
}

fn assert_listed_tools_resolve(server: &lumvise_mcp_core::LumviseMcpServer, tools: &[Value]) {
    for tool in tools {
        let arguments = match tool["name"].as_str().unwrap() {
            "set_current_project" => json!({"project_root":null}),
            "invoke_app_plugin_capability" => json!({"plugin_id":"builtin.knowledge",
                "capability_id":"search_knowledge", "input":{"query":"catalog"}}),
            "app_plugin.builtin.assistant.start_assistant_session" => {
                json!({"prompt":"Catalog test"})
            }
            _ => json!({"query":"catalog"}),
        };
        let response = response_value(
            server,
            json!({"jsonrpc":"2.0", "id":tool["name"], "method":"tools/call",
                "params":{"name":tool["name"], "arguments":arguments}}),
        );
        assert!(
            response.get("error").is_none(),
            "listed tool {} did not resolve: {response}",
            tool["name"]
        );
        assert_eq!(response["result"]["isError"], false, "{response}");
    }
}
