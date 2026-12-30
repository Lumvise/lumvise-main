//! Scripted accepted I/O exercises the real Knowledge exports and journal without a website.
use super::*;
use crate::KnowledgePlugin;
use crate::documents::test_graph::FakeDocumentGraph;
use lumvise_contracts::SemanticRecordRef;
use lumvise_plugin_sdk::{HostCallTransport, PluginApplication, PluginContext};
use serde_json::json;
use std::collections::BTreeMap;

const PROJECT: &str = "22222222-2222-4222-8222-222222222222";
const ROOT: &str = "lumvise://projects/22222222-2222-4222-8222-222222222222";

#[derive(Default)]
struct AcceptedOnlineDocumentHost {
    journal: FakeDocumentGraph,
    elements: BTreeMap<String, Value>,
    artifacts: BTreeMap<String, Value>,
    selected: BTreeMap<String, String>,
    batches: Vec<Value>,
}

fn qualified(id: &str) -> String {
    format!("online:{PROJECT}:{}", hex::encode(id))
}

impl AcceptedOnlineDocumentHost {
    fn call(&mut self, export: &str, input: Value) -> Result<Value, PluginError> {
        KnowledgePlugin::default().dispatch(export, input, &mut PluginContext::for_test(self))
    }

    fn selection(&self) -> Value {
        json!({"project_root":ROOT,"project_id":PROJECT,"selection_id":"working",
            "source_context":"local","generation":self.batches.len()})
    }

    fn membership(&self, query: &Value) -> Value {
        let paths = &query["structure_coverage"]["partition"]["replace_paths"];
        let mut records = self
            .selected
            .iter()
            .filter(|(path, _)| {
                paths
                    .as_array()
                    .is_some_and(|paths| paths.contains(&json!(path)))
            })
            .map(|(_, id)| SemanticRecordRef::element(id))
            .collect::<Vec<_>>();
        records.extend(
            query["artifact_ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .filter(|id| self.artifacts.contains_key(*id))
                .map(SemanticRecordRef::artifact),
        );
        json!({"membership":{"selection":self.selection(),"expected":{
            "generation":self.batches.len(),"records":records,"connection_ids":[],"artifact_edits":{}}}})
    }

    fn scoped(&self, input: &Value) -> Value {
        let path = input["request"]["Location"]["path"].as_str().unwrap();
        let elements = self
            .selected
            .get(path)
            .map(|id| self.elements[id].clone())
            .into_iter()
            .collect::<Vec<_>>();
        json!({"project_root":ROOT,"elements":elements,"relationships":[]})
    }

    fn resolve(&self, record: &Value) -> Value {
        let id = record["record_id"].as_str().unwrap();
        let (state, body) = if record["kind"] == "element" {
            ("element", self.elements.get(id))
        } else {
            ("artifact", self.artifacts.get(id))
        };
        json!({"revision":body.map(|body| json!({"record":record,"element_scope":null,
            "body":{"state":state,"record":body},"artifact_state":null,
            "created_at_ms":1,"pruned_at_ms":null,"successors":[]}))})
    }

    fn publish(&mut self, batch: &Value) -> Value {
        self.batches.push(batch.clone());
        let mut remaps = self.store_artifacts(batch);
        remaps.extend(self.store_elements(batch, &remaps));
        json!({"output":{"accepted":true,"publication":{"outcome":"accepted","value":{
            "operation_id":batch["ingestion_job_id"],"selection":self.selection(),"producer_base":null,
            "accepted_scope":{"generation":self.batches.len(),"records":[],"connection_ids":[],"artifact_edits":{}},
            "commit_version":self.batches.len(),"remaps":remaps,"revision_links":[]}}}})
    }

    fn store_artifacts(&mut self, batch: &Value) -> Vec<Value> {
        batch["semantic_artifacts"].as_array().into_iter().flatten().map(|body| {
            let incoming = body["artifact_id"].as_str().unwrap();
            let accepted = if self.batches.len() == 2 { qualified(incoming) } else { qualified("updated-body") };
            let mut stored = body.clone();
            stored["artifact_id"] = json!(accepted);
            self.artifacts.insert(accepted.clone(), stored);
            json!({"incoming":SemanticRecordRef::artifact(incoming),"accepted":SemanticRecordRef::artifact(accepted)})
        }).collect()
    }

    fn store_elements(&mut self, batch: &Value, bodies: &[Value]) -> Vec<Value> {
        batch["semantic_elements"].as_array().unwrap().iter().map(|element| {
            let incoming = element["semantic_element_id"].as_str().unwrap();
            let accepted = if self.batches.len() <= 2 { qualified(incoming) } else { qualified(&format!("locator-{}", self.batches.len())) };
            let mut stored = stored_element(element, &accepted);
            if let Some(body) = bodies.first() {
                stored["metadata"]["indexer_metadata"]["knowledge_document"]["artifact_id"] = body["accepted"]["record_id"].clone();
            }
            self.selected.insert(element["path"].as_str().unwrap().into(), accepted.clone());
            self.elements.insert(accepted.clone(), stored);
            json!({"incoming":SemanticRecordRef::element(incoming),"accepted":SemanticRecordRef::element(accepted)})
        }).collect()
    }
}

fn stored_element(element: &Value, accepted: &str) -> Value {
    json!({"semantic_element_id":accepted,"semantic_source_id":element["semantic_source_id"],
        "project_root":ROOT,"path":element["path"],"element_kind":element["semantic_element_type"],
        "name":element["semantic_element_name"],"parent_element_id":null,"content_fingerprint":null,
        "start_line":null,"end_line":null,"lifecycle":"active","revision_dependencies":[],
        "metadata":{"provider_instance_id":"knowledge.documents","indexer_metadata":element["metadata"]}})
}

impl AcceptedOnlineDocumentHost {
    fn semantic_read(&self, input: &Value) -> Option<Value> {
        Some(match input["operation"].as_str()? {
            "project_identity" => json!({"identity":{"project_id":PROJECT}}),
            "revision_selection_members" => self.membership(&input["query"]),
            "scoped_read" => self.scoped(input),
            "resolve_revision" => self.resolve(&input["record"]),
            "artifact" => {
                json!({"artifact":self.artifacts.get(input["artifact_id"].as_str().unwrap())})
            }
            _ => return None,
        })
    }
}

impl HostCallTransport for AcceptedOnlineDocumentHost {
    fn host_call(&mut self, capability: &str, input: Value) -> Result<Value, PluginError> {
        if capability == "storage.semantic"
            && let Some(reply) = self.semantic_read(&input)
        {
            return Ok(reply);
        }
        if capability == "plugin.invoke" && input["export_id"] == "ingest_index_batch" {
            return Ok(self.publish(&input["input"]));
        }
        self.journal.host_call(capability, input)
    }
}

fn receipt(host: &mut AcceptedOnlineDocumentHost, action: &str) -> Value {
    host.call(
        "get_document_write_receipt",
        json!({"project_root":ROOT,"action":action,"operation_id":action}),
    )
    .unwrap()
}

fn accepted_call(host: &mut AcceptedOnlineDocumentHost, export: &str, input: Value) -> Value {
    let output = host.call(export, input.clone()).unwrap();
    let before = host.batches.len();
    assert_eq!(host.call(export, input).unwrap(), output);
    assert_eq!(
        host.batches.len(),
        before,
        "operation replay must not publish again"
    );
    output
}

fn create_online_document(host: &mut AcceptedOnlineDocumentHost) -> Value {
    let output = accepted_call(
        host,
        "create_document",
        json!({"project_root":ROOT,
        "document_id":"online-report","document_kind":"report","title":"Report",
        "content":"Original report","operation_id":"create"}),
    );
    assert_eq!(output["document"]["content"], "Original report");
    assert_eq!(output["document"]["revision"], 1);
    assert_eq!(receipt(host, "create")["lifecycle_revision"], 1);
    assert_eq!(
        receipt(host, "create")["document_revision"]["semantic_element_id"],
        output["document"]["semantic_element_id"]
    );
    output["document"].clone()
}

fn update_online_document(host: &mut AcceptedOnlineDocumentHost, original: &Value) -> Value {
    let output = accepted_call(
        host,
        "update_document",
        json!({"project_root":ROOT,"document_id":"online-report",
        "expected_semantic_element_id":original["semantic_element_id"],"expected_revision":1,
        "content":"Edited report","operation_id":"update"}),
    );
    assert_eq!(output["document"]["content"], "Edited report");
    assert_eq!(output["document"]["revision"], 2);
    assert_eq!(receipt(host, "update")["lifecycle_revision"], 2);
    assert_eq!(
        output["document"]["semantic_element_id"],
        qualified("locator-3")
    );
    output["document"].clone()
}

#[test]
fn online_receipts_allow_document_create_update_delete_and_operation_replay() {
    let mut host = AcceptedOnlineDocumentHost::default();
    let created = create_online_document(&mut host);
    let updated = update_online_document(&mut host, &created);
    let deleted = accepted_call(
        &mut host,
        "delete_document",
        json!({"project_root":ROOT,"document_id":"online-report",
        "expected_semantic_element_id":updated["semantic_element_id"],"expected_revision":2,"operation_id":"delete"}),
    );
    assert_eq!(deleted["deleted"], true);
    assert_eq!(receipt(&mut host, "delete")["state"], "accepted");
    assert_eq!(
        receipt(&mut host, "delete")["document_revision"]["semantic_element_id"],
        qualified("locator-4")
    );
    assert_eq!(
        host.call(
            "get_document",
            json!({"project_root":ROOT,"document_id":"online-report"})
        )
        .unwrap_err()
        .code,
        "document_not_found"
    );
    assert_eq!(host.batches.len(), 4);
    assert_eq!(receipt(&mut host, "create")["lifecycle_revision"], 1);
}

#[test]
fn a_local_receipt_cannot_redirect_the_frozen_payload_to_a_different_record() {
    let batch = json!({"project_root":"/local","semantic_elements":[{"metadata":{"knowledge_document":{
        "document_id":"report","artifact_id":"frozen-body"}}}],"semantic_artifacts":[{"artifact_id":"frozen-body",
        "metadata":{"knowledge_document":{"document_id":"report","revision":7}}}]});
    let receipt = json!({"remaps":[{"incoming":SemanticRecordRef::artifact("frozen-body"),
        "accepted":SemanticRecordRef::artifact("different-body")}]});
    assert_eq!(
        accepted_lifecycle_revision(&batch, &receipt)
            .unwrap_err()
            .code,
        "invalid_document_receipt"
    );
}

#[test]
fn an_online_receipt_does_not_bless_an_unrelated_frozen_payload_locator() {
    let batch = json!({"project_root":ROOT,"revision_observation":{"project_id":PROJECT},"ingestion_job_id":"save",
        "semantic_elements":[{"metadata":{"knowledge_document":{"document_id":"report","artifact_id":"unrelated"}}}],
        "semantic_artifacts":[{"artifact_id":"frozen-body","metadata":{"knowledge_document":{"document_id":"report","revision":7}}}]});
    let receipt = json!({"remaps":[{"incoming":SemanticRecordRef::artifact("frozen-body"),
        "accepted":SemanticRecordRef::artifact(qualified("frozen-body"))}]});
    assert_eq!(
        accepted_lifecycle_revision(&batch, &receipt)
            .unwrap_err()
            .code,
        "invalid_document_receipt"
    );
}
