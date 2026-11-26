use super::*;
use crate::{GRAPH_PROVIDERS_EXPORT_ID, SemanticPlugin};
use lumvise_plugin_sdk::{HostCallTransport, PluginApplication};
use serde_json::json;

struct FakeHistoricalProvider;

impl HostCallTransport for FakeHistoricalProvider {
    fn host_call(&mut self, capability: &str, input: Value) -> Result<Value, PluginError> {
        match (capability, input["operation"].as_str()) {
            ("storage.semantic", Some("project_roots")) => {
                Ok(json!({"project_roots":["/history"]}))
            }
            ("storage.plugin", Some("get_row")) => Ok(json!({"row":null})),
            ("storage.plugin", Some("list_rows")) => Ok(json!({"next_after_key":null,"rows":[
                {"value":{"created_at":"2020-01-01T00:00:00Z","updated_at":"2020-01-02T00:00:00Z"}},
                {"value":{"created_at":"2020-02-01T00:00:00Z","updated_at":"2020-02-03T00:00:00Z"}}
            ]})),
            _ => Err(PluginError::new(
                "unexpected_provider_write",
                format!(
                    "provider capability `{capability}` input `{input}`; expected read-only discovery"
                ),
                false,
            )),
        }
    }
}

#[test]
fn historical_provider_reads_retain_log_timestamps_without_writes() {
    let mut host = FakeHistoricalProvider;
    let mut context = PluginContext::for_test(&mut host);
    let first = SemanticPlugin
        .dispatch(GRAPH_PROVIDERS_EXPORT_ID, json!({}), &mut context)
        .unwrap();
    assert_eq!(
        first["providers"][0]["registeredAt"],
        "2020-01-01T00:00:00Z"
    );
    assert_eq!(first["providers"][0]["lastSeenAt"], "2020-02-03T00:00:00Z");
    let second = SemanticPlugin
        .dispatch(GRAPH_PROVIDERS_EXPORT_ID, json!({}), &mut context)
        .unwrap();
    assert_eq!(second, first);
}
