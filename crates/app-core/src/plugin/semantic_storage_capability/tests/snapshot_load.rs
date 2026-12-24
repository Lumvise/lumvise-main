//! Repeatable cold analysis measurement through the real storage broker and frame codec.
use super::*;
use lumvise_plugin_protocol::{
    CURRENT_PROTOCOL_VERSION, FrameCodec, MessageBody, WireMessage, WireOutcome,
};
use lumvise_plugin_sdk::{HostCallTransport, PluginApplication, PluginContext, PluginError};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

const ELEMENT_COUNT: usize = 66_000;
const EDGE_COUNT: usize = 36_000;

struct MeasuredPersistence {
    local: Arc<LocalPersistence>,
    elapsed: Mutex<Duration>,
}

impl SemanticPersistence for MeasuredPersistence {
    fn execute(
        &self,
        operation: SemanticOperation,
        control: &InvocationControl,
    ) -> lumvise_db_core::Result<SemanticResult> {
        let started = Instant::now();
        let result = SemanticPersistence::execute(self.local.as_ref(), operation, control);
        *self.elapsed.lock().unwrap() += started.elapsed();
        result
    }

    fn readiness(&self) -> lumvise_db_core::Result<lumvise_db_core::SemanticReadiness> {
        SemanticPersistence::readiness(self.local.as_ref())
    }
}

struct MeasuredHost {
    persistence: Arc<MeasuredPersistence>,
    broker: AppCoreHostCapabilityBroker,
    phases: BTreeMap<&'static str, Duration>,
    calls: BTreeMap<String, usize>,
    frame_bytes: usize,
}

impl MeasuredHost {
    fn new(local: Arc<LocalPersistence>) -> Self {
        let persistence = Arc::new(MeasuredPersistence {
            local: local.clone(),
            elapsed: Mutex::default(),
        });
        Self {
            broker: AppCoreHostCapabilityBroker::new(persistence.clone(), local),
            persistence,
            phases: BTreeMap::new(),
            calls: BTreeMap::new(),
            frame_bytes: 0,
        }
    }

    fn round_trip(&mut self, message: WireMessage) -> WireMessage {
        let codec = FrameCodec::default();
        let started = Instant::now();
        let frame = codec.encode(&message).unwrap();
        *self.phases.entry("protobuf_encode").or_default() += started.elapsed();
        self.frame_bytes += frame.len();
        let started = Instant::now();
        let decoded = codec.decode(&frame).unwrap();
        *self.phases.entry("protobuf_decode").or_default() += started.elapsed();
        let started = Instant::now();
        drop(message);
        *self.phases.entry("host_value_drop").or_default() += started.elapsed();
        decoded
    }

    fn reset(&mut self) {
        self.phases.clear();
        self.calls.clear();
        self.frame_bytes = 0;
        *self.persistence.elapsed.lock().unwrap() = Duration::ZERO;
    }

    fn report(&self, export: &str, state: &str, total: Duration) {
        let host_time: Duration = self.phases.values().sum();
        let persistence = *self.persistence.elapsed.lock().unwrap();
        let phases_ms = self
            .phases
            .iter()
            .map(|(phase, elapsed)| (*phase, elapsed.as_secs_f64() * 1000.0))
            .collect::<BTreeMap<_, _>>();
        eprintln!(
            "{}",
            json!({"export":export, "state":state, "elements":ELEMENT_COUNT,
            "edges":EDGE_COUNT, "total_ms":total.as_secs_f64()*1000.0,
            "db_ms":persistence.as_secs_f64()*1000.0, "phases_ms":phases_ms,
            "plugin_decode_filter_dispatch_ms":total.saturating_sub(host_time).as_secs_f64()*1000.0,
            "calls":self.calls, "frame_bytes":self.frame_bytes})
        );
    }
}

impl HostCallTransport for MeasuredHost {
    fn host_call(&mut self, capability: &str, input: Value) -> Result<Value, PluginError> {
        let operation = input["operation"].as_str().unwrap().to_owned();
        *self.calls.entry(operation).or_default() += 1;
        let output = self.read_broker(capability, input);
        match self.round_trip(host_result_message(output)).body {
            MessageBody::HostHostResult {
                outcome: WireOutcome::Succeeded { value },
                ..
            } => Ok(value),
            _ => panic!("expected successful host result"),
        }
    }
}

impl MeasuredHost {
    fn read_broker(&mut self, capability: &str, input: Value) -> Value {
        let started = Instant::now();
        let output = self
            .broker
            .invoke(HostCapabilityRequest {
                capability_id: capability.into(),
                ..request(SEMANTIC_PLUGIN_ID, input)
            })
            .unwrap();
        *self.phases.entry("broker_including_db").or_default() += started.elapsed();
        if let Some(elements) = output["elements"].as_array() {
            assert_eq!(elements.len(), ELEMENT_COUNT);
            assert_eq!(
                output["relationships"].as_array().unwrap().len(),
                EDGE_COUNT
            );
        }
        output
    }
}

fn host_result_message(output: Value) -> WireMessage {
    WireMessage {
        protocol: CURRENT_PROTOCOL_VERSION,
        body: MessageBody::HostHostResult {
            session_id: "snapshot-load".into(),
            call_id: "snapshot-load".into(),
            outcome: WireOutcome::Succeeded { value: output },
        },
    }
}

fn benchmark_element(index: usize) -> lumvise_db_core::SemanticElement {
    let mut value = element_for("/repo", &format!("snapshot-element-{index:06}"));
    value["element_kind"] = json!("function");
    value["path"] = json!(format!("src/module_{}/lib.rs", index / 30));
    value["name"] = json!(format!("snapshot_function_{index:06}"));
    value["start_line"] = json!((index % 30) * 20 + 1);
    value["end_line"] = json!((index % 30) * 20 + 18);
    value["metadata"] = json!({"indexer_metadata":{"language":"rust","signature":format!("pub fn snapshot_function_{index:06}(&self) -> Result<(), SnapshotError>"),"visibility":"public"}});
    serde_json::from_value(value).unwrap()
}

fn benchmark_relationship(index: usize) -> lumvise_db_core::SemanticRelationship {
    serde_json::from_value(json!({"project_root":"/repo",
        "source_element_id":format!("snapshot-element-{index:06}"),
        "target_element_id":format!("snapshot-element-{:06}",index+1),
        "relationship_kind":"calls", "label":"calls", "metadata":{"origin":"static"}
    }))
    .unwrap()
}

fn seed_snapshot(local: &LocalPersistence) {
    let observation: lumvise_contracts::SemanticIndexObservation =
        serde_json::from_value(observed_revision(local)).unwrap();
    let outcome = semantic_result(
        local,
        SemanticOperation::PublishRevisions(seed_publication(observation)),
    );
    assert!(matches!(
        outcome,
        SemanticResult::RevisionPublication(
            lumvise_db_core::SemanticRevisionPublicationOutcome::Accepted(_)
        )
    ));
}

fn seed_publication(
    observation: lumvise_contracts::SemanticIndexObservation,
) -> lumvise_db_core::SemanticRevisionPublication {
    lumvise_db_core::SemanticRevisionPublication {
        operation_id: "snapshot-load-seed".into(),
        project_root: "/repo".into(),
        project_id: observation.project_id,
        selection_id: observation.selection_id,
        source_context: observation.source_context,
        producer_base: None,
        expected: observation.expected,
        structure: Some(lumvise_db_core::SemanticRevisionStructure {
            partition: None,
            elements: (0..ELEMENT_COUNT).map(benchmark_element).collect(),
            relationships: (0..EDGE_COUNT).map(benchmark_relationship).collect(),
        }),
        artifacts: vec![],
        removed_artifact_ids: vec![],
        source_anchor: None,
    }
}

fn measure_analysis(host: &mut MeasuredHost, export: &str, state: &str) -> Value {
    host.reset();
    let started = Instant::now();
    let output = lumvise_plugin_semantic::SemanticPlugin
        .dispatch(
            export,
            json!({"project_root":"/repo", "query":"absent-snapshot-needle"}),
            &mut PluginContext::for_test(host),
        )
        .unwrap();
    host.report(export, state, started.elapsed());
    assert_eq!(output["total"], 0);
    output
}

#[test]
#[ignore = "seeds 66k elements and 36k edges; run explicitly with --ignored --nocapture"]
fn measure_cold_analysis_snapshot_load() {
    let local = persistence();
    let started = Instant::now();
    seed_snapshot(&local);
    eprintln!(
        "{}",
        json!({"seed_ms":started.elapsed().as_secs_f64()*1000.0})
    );
    let mut host = MeasuredHost::new(local.clone());
    for export in ["search_graph", "check_index_coverage"] {
        let cold = measure_analysis(&mut host, export, "cold");
        assert_eq!(measure_analysis(&mut host, export, "warm"), cold);
        assert_eq!(
            host.calls,
            BTreeMap::from([("project_structure_revision".into(), 1)])
        );
        publish_unrelated_element(&local, export);
        let reloaded = measure_analysis(&mut host, export, "cold_after_commit");
        assert!(
            reloaded["commit_version"].as_i64().unwrap() > cold["commit_version"].as_i64().unwrap()
        );
        assert_eq!(host.calls.get("project_structure_revision"), Some(&1));
    }
}

fn publish_unrelated_element(local: &LocalPersistence, export: &str) {
    let element = serde_json::from_value(element_for(
        "/snapshot-unrelated-commit",
        &format!("commit-{export}"),
    ))
    .unwrap();
    semantic_result(
        local,
        SemanticOperation::SyncStructure {
            project_root: "/snapshot-unrelated-commit".into(),
            elements: vec![element],
            relationships: vec![],
        },
    );
}
