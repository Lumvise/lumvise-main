use super::*;
use ed25519_dalek::SigningKey;
use lumvise_db_core::{
    PersistenceResult, SemanticOperation, SemanticPersistence, SemanticProjectAccess,
    SemanticReadiness, SemanticResult,
};
use lumvise_mcp_core::{
    APP_BRIDGE_PROTOCOL_MAJOR, AppBridgeInvocationRequestV3, AppBridgeInvocationResponseV3,
};
use lumvise_plugin_package::{
    BuildPackageRequest, ExecutionMode, ExportDescriptor, ExportSurface, HostCompatibility,
    PluginManifest, ProtocolRange, PublisherIdentity, build_package, install_verified_package,
    verify_package,
};
use lumvise_plugin_protocol::CURRENT_PROTOCOL_VERSION;
use lumvise_resource_routing::InvocationControl;
use prost::Message;
use sha2::{Digest, Sha256};

const PLUGIN: &str = "blocking-project-plugin";
const TOOL: &str = "look";
const EXECUTABLE: &str = "bin/never-started";

/// Looks projects up like a blocking web client: it runs and drops its own runtime,
/// which panics on an async thread.
struct FakeOnlineProjects(Arc<dyn SemanticPersistence>);

impl SemanticPersistence for FakeOnlineProjects {
    fn readiness(&self) -> PersistenceResult<SemanticReadiness> {
        self.0.readiness()
    }

    fn execute(
        &self,
        operation: SemanticOperation,
        control: &InvocationControl,
    ) -> PersistenceResult<SemanticResult> {
        if !matches!(operation, SemanticOperation::ProjectAccess { .. }) {
            return self.0.execute(operation, control);
        }
        Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {});
        Ok(SemanticResult::ProjectAccess(SemanticProjectAccess::Denied))
    }
}

fn install_tool(app: &AppCore, workspace: &std::path::Path) {
    let executable = b"never started".to_vec();
    let major = u32::from(CURRENT_PROTOCOL_VERSION.major);
    let key = SigningKey::from_bytes(&[7; 32]);
    let archive = workspace.join("plugin.lvp");
    let manifest = PluginManifest {
        schema_version: 1,
        publisher: PublisherIdentity {
            publisher_id: "lumvise.test".into(),
            key_id: "blocking-project.1".into(),
        },
        plugin_id: PLUGIN.into(),
        plugin_version: "1.0.0".into(),
        protocol: ProtocolRange {
            min: major,
            max: major,
        },
        targets: BTreeMap::from([("test".into(), EXECUTABLE.into())]),
        files: BTreeMap::from([(EXECUTABLE.into(), hex::encode(Sha256::digest(&executable)))]),
        exports: vec![ExportDescriptor {
            id: TOOL.into(),
            name: "Look".into(),
            description: String::new(),
            surface: ExportSurface::McpTool,
            input_schema: json!({"type": "object"}),
            output_schema: json!({"type": "object"}),
            admission: None,
            execution: ExecutionMode::Foreground,
        }],
        host_capabilities: Vec::new(),
    };
    let files = BTreeMap::from([(EXECUTABLE.into(), executable)]);
    build_package(
        &archive,
        BuildPackageRequest {
            manifest,
            files,
            signing_key: &key,
        },
    )
    .unwrap();
    let host = HostCompatibility::new(major, "test");
    let verified = verify_package(&archive, &key.verifying_key(), &host).unwrap();
    let installed = install_verified_package(&verified, &workspace.join("installed")).unwrap();
    app.plugin_system().install(&installed).unwrap();
}

/// Sends one agent call for the project "lumvise://projects/one" and returns the whole HTTP answer.
fn call(query: &str) -> Vec<u8> {
    let workspace = tempfile::tempdir().unwrap();
    let mut app = AppCore::in_memory().unwrap();
    app.install_bridge_credential_store(Arc::new(Mutex::new(std::collections::HashMap::from([(
        "secret".into(),
        u64::MAX,
    )]))))
    .unwrap();
    install_tool(&app, workspace.path());
    app.semantic = Arc::new(FakeOnlineProjects(Arc::clone(&app.semantic)));
    app.mcp_session_membership
        .register("conversation", "lumvise://projects/one")
        .unwrap();
    let server = ScopedMcpHttpServer::spawn(Arc::new(app)).unwrap();
    let deadline = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        + Duration::from_secs(30);
    let body = AppBridgeInvocationRequestV3 {
        protocol_major: APP_BRIDGE_PROTOCOL_MAJOR,
        connector_credential: None,
        connector_connection_id: None,
        request_id: "one".into(),
        owner_id: "owner".into(),
        session_id: "conversation".into(),
        scope_id: Some(lumvise_contracts::KNOWLEDGE_MCP_SCOPE.into()),
        scope_epoch: None,
        deadline_unix_ms: deadline.as_millis() as u64,
        plugin_id: PLUGIN.into(),
        capability_id: TOOL.into(),
        input_json: b"{}".to_vec(),
    }
    .encode_to_vec();
    let mut client = TcpStream::connect(server.base_url().trim_start_matches("http://")).unwrap();
    write!(
        client,
        "POST /api/mcp/plugins/invoke-v3{query} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .unwrap();
    client.write_all(&body).unwrap();
    let mut answer = Vec::new();
    std::io::Read::read_to_end(&mut client, &mut answer).unwrap();
    answer
}

#[test]
fn an_agent_call_may_look_its_project_up_with_a_blocking_web_client() {
    let answer = call("?credential=secret");
    let start = answer
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("an HTTP answer instead of a closed connection");
    let response = AppBridgeInvocationResponseV3::decode(&answer[start + 4..]).unwrap();
    assert!(
        response
            .message
            .contains("expected current project membership"),
        "{response:?}"
    );
}

#[test]
fn an_agent_call_without_the_app_credential_is_refused_before_anything_is_read() {
    for query in ["", "?credential=guess"] {
        let answer = String::from_utf8(call(query)).unwrap();
        assert!(answer.starts_with("HTTP/1.1 401 "), "{answer}");
    }
}
