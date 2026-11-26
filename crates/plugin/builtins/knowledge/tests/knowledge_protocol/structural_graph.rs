//! Real Knowledge Protobuf calls delegate to Semantic over a scoped fixture graph.
use super::*;
use lumvise_plugin_knowledge::{
    ASSISTANT_GET_DEPENDENCIES_EXPORT_ID, ASSISTANT_GET_TREE_EXPORT_ID,
};
use lumvise_plugin_runtime::{PluginInvocationClass, PluginInvocationContext};
use lumvise_plugin_sdk::{HostCallTransport, PluginApplication, PluginContext, PluginError};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const ROOT: &str = "/structural-fixture";

struct StructuralGraphHost {
    broker: AppCoreHostCapabilityBroker,
    scope: PluginInvocationContext,
}

impl StructuralGraphHost {
    fn new() -> Self {
        let persistence = Arc::new(LocalPersistence::in_memory().unwrap());
        seed_structural_graph(persistence.as_ref());
        let broker = AppCoreHostCapabilityBroker::new(persistence.clone(), persistence);
        let scope = PluginInvocationContext::new(
            "structural-read",
            "builtin.assistant",
            PluginInvocationClass::Foreground,
            Instant::now() + Duration::from_secs(60),
        )
        .with_route_identity("structural-session", Some("assistant_session".into()))
        .with_scope_epoch(Some(1));
        broker
            .invoke_controlled(
                structural_request(
                    "builtin.assistant",
                    "runtime.knowledge_scope",
                    json!({
                        "operation":"bind_assistant", "session_id":"structural-session",
                        "session_epoch":1, "active":true, "project_root":ROOT
                    }),
                ),
                &scope,
            )
            .unwrap();
        Self { broker, scope }
    }

    fn invoke_semantic(&self, export: &str, request: Value) -> Result<Value, PluginError> {
        assert_eq!(request["plugin_id"], "builtin.semantic");
        let target = request["export_id"].as_str().unwrap();
        let schema = lumvise_plugin_semantic::package_manifest_source("test", &"a".repeat(64))
            .exports
            .into_iter()
            .find(|candidate| candidate.id == target)
            .unwrap()
            .input_schema;
        for key in request["input"].as_object().unwrap().keys() {
            assert!(
                schema["properties"].get(key).is_some(),
                "unexpected Semantic field {key}"
            );
        }
        let context = self
            .scope
            .clone()
            .enter_plugin(PLUGIN_ID, export)
            .enter_plugin("builtin.semantic", target);
        let mut transport = StructuralSemanticTransport {
            host: &self.broker,
            context: &context,
        };
        lumvise_plugin_semantic::SemanticPlugin
            .dispatch(
                target,
                request["input"].clone(),
                &mut PluginContext::for_test(&mut transport),
            )
            .map(|output| json!({"output":output}))
    }

    fn call(&self, process: &mut KnowledgePluginProcess, export: &str, mut input: Value) -> Value {
        input["mcp_owner_id"] = json!("builtin.assistant");
        input["plugin_id"] = json!(PLUGIN_ID);
        input["session_id"] = json!("structural-session");
        let mut response = process.exchange(MessageBody::HostInvoke {
            session_id: "structural-session".into(),
            invocation_id: export.into(),
            capability_id: export.into(),
            input,
        });
        loop {
            match response.body {
                MessageBody::PluginResult {
                    outcome: WireOutcome::Succeeded { value },
                    ..
                } => return value,
                MessageBody::PluginHostCall {
                    session_id,
                    call_id,
                    capability_id,
                    input,
                    ..
                } => {
                    assert_eq!(capability_id, "plugin.invoke");
                    let value = self
                        .invoke_semantic(export, input)
                        .expect("real Semantic read");
                    response = process.exchange(MessageBody::HostHostResult {
                        session_id,
                        call_id,
                        outcome: WireOutcome::Succeeded { value },
                    });
                }
                other => panic!("expected structural read result, got {other:?}"),
            }
        }
    }
}

struct StructuralSemanticTransport<'a> {
    host: &'a AppCoreHostCapabilityBroker,
    context: &'a PluginInvocationContext,
}

impl HostCallTransport for StructuralSemanticTransport<'_> {
    fn host_call(&mut self, capability: &str, input: Value) -> Result<Value, PluginError> {
        self.host
            .invoke_controlled(
                structural_request("builtin.semantic", capability, input),
                self.context,
            )
            .map_err(|error| PluginError::new("structural_fixture_host", error.to_string(), false))
    }
}

fn structural_request(plugin: &str, capability: &str, input: Value) -> HostCapabilityRequest {
    HostCapabilityRequest {
        plugin_id: plugin.into(),
        invocation_id: "structural-read".into(),
        call_id: "structural-call".into(),
        capability_id: capability.into(),
        required_version: "^1.4.0".into(),
        input,
    }
}

fn seed_structural_graph(persistence: &LocalPersistence) {
    let mut folder = test_element("folder:src", ROOT);
    folder.element_kind = "folder".into();
    folder.path = "src".into();
    let mut caller = test_element("fn:caller", ROOT);
    caller.parent_element_id = Some("folder:src".into());
    let callee = test_element("fn:callee", ROOT);
    let edges = [
        ("folder:src", "fn:caller", "contains"),
        ("fn:caller", "fn:callee", "calls"),
    ]
    .map(|(source, target, kind)| {
        serde_json::from_value(json!({
            "project_root":ROOT, "source_element_id":source, "target_element_id":target,
            "relationship_kind":kind, "label":kind, "lifecycle":"active", "metadata":{}
        }))
        .unwrap()
    });
    SemanticPersistence::execute(
        persistence,
        SemanticOperation::SyncStructure {
            project_root: ROOT.into(),
            elements: vec![folder, caller, callee],
            relationships: edges.into(),
        },
        &InvocationControl::sixty_seconds(),
    )
    .unwrap();
}

#[test]
fn assistant_graph_aliases_return_children_and_dependency_edges_through_semantic() {
    let host = StructuralGraphHost::new();
    let mut process = KnowledgePluginProcess::launch();
    let ready = process.exchange(MessageBody::HostHello {
        session_id: "structural-session".into(),
        host_id: "structural-test".into(),
        package_digest: "test".into(),
    });
    assert!(matches!(ready.body, MessageBody::PluginReady { .. }));
    let tree = host.call(
        &mut process,
        ASSISTANT_GET_TREE_EXPORT_ID,
        json!({"project_root":ROOT, "semantic_element_id":"folder:src", "max_depth":1}),
    );
    assert_eq!(tree["project_root"], ROOT);
    assert_eq!(tree["total_nodes"], 2);
    assert_eq!(
        tree["roots"][0]["element"]["semantic_element_id"],
        "folder:src"
    );
    assert_eq!(tree["roots"][0]["children"].as_array().unwrap().len(), 1);
    assert_eq!(
        tree["roots"][0]["children"][0]["element"]["semantic_element_id"],
        "fn:caller"
    );
    assert_eq!(tree["roots"][0]["children"][0]["children"], json!([]));
    for (id, direction, expected) in [
        ("fn:caller", "dependencies", "fn:callee"),
        ("fn:callee", "dependents", "fn:caller"),
    ] {
        let graph = host.call(&mut process, ASSISTANT_GET_DEPENDENCIES_EXPORT_ID,
            json!({"semantic_element_id":id, "direction":direction, "max_depth":1, "include_descendants":false}));
        assert_eq!(graph["project_root"], ROOT);
        assert_eq!(graph["direction"], direction);
        let branches = graph["root"][direction].as_array().unwrap();
        assert_eq!(branches.len(), 1);
        assert_eq!(
            branches[0]["node"]["element"]["semantic_element_id"],
            expected
        );
        assert_eq!(
            branches[0]["relationship"]["source_element_id"],
            "fn:caller"
        );
        assert_eq!(
            branches[0]["relationship"]["target_element_id"],
            "fn:callee"
        );
        assert_eq!(branches[0]["relationship"]["relationship_kind"], "calls");
    }
    let stopped = process.exchange(MessageBody::HostShutdown {
        session_id: "structural-session".into(),
        reason: Some("structural proof complete".into()),
    });
    assert!(matches!(stopped.body, MessageBody::PluginStopped { .. }));
    process.wait_for_success();
}
