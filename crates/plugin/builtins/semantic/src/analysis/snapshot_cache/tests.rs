use super::*;
use lumvise_plugin_sdk::HostCallTransport;
use serde_json::Value;

struct PublishingHost {
    revisions: VecDeque<i64>,
    snapshot_revision: i64,
    snapshot_loads: usize,
}

impl HostCallTransport for PublishingHost {
    fn host_call(&mut self, capability: &str, input: Value) -> Result<Value, PluginError> {
        assert_eq!(capability, "storage.semantic");
        match input["operation"].as_str().unwrap() {
            "semantic_revision" => {
                Ok(json!({"commit_version": self.revisions.pop_front().unwrap()}))
            }
            "project_snapshot" | "search_project_structure" => {
                self.snapshot_loads += 1;
                Ok(
                    json!({"project_root":"/publication", "commit_version":self.snapshot_revision,
                    "published_at":"now", "elements":[], "relationships":[], "artifacts":[]}),
                )
            }
            unexpected => {
                panic!("unexpected operation `{unexpected}`; expected revision or snapshot read")
            }
        }
    }
}

#[test]
fn publication_during_load_cannot_leave_an_older_view_cached() {
    let mut host = PublishingHost {
        revisions: VecDeque::from([7, 7, 7, 8, 8, 8]),
        snapshot_revision: 7,
        snapshot_loads: 0,
    };
    let mut cache = SnapshotCache {
        entries: VecDeque::new(),
    };
    assert_eq!(
        cache
            .load(
                "/publication",
                true,
                &mut PluginContext::for_test(&mut host)
            )
            .unwrap()
            .commit_version,
        7
    );
    host.snapshot_revision = 8;
    assert_eq!(
        cache
            .load(
                "/publication",
                false,
                &mut PluginContext::for_test(&mut host)
            )
            .unwrap()
            .commit_version,
        8
    );
    assert_eq!(
        cache
            .load(
                "/publication",
                true,
                &mut PluginContext::for_test(&mut host)
            )
            .unwrap()
            .commit_version,
        8
    );
    assert_eq!(host.snapshot_loads, 3);
}

#[test]
fn publication_after_snapshot_read_rejects_stale_records_and_retries() {
    let mut host = PublishingHost {
        revisions: VecDeque::from([7, 8, 8, 8]),
        snapshot_revision: 7,
        snapshot_loads: 0,
    };
    let mut cache = SnapshotCache {
        entries: VecDeque::new(),
    };
    let error = cache
        .load(
            "/publication",
            false,
            &mut PluginContext::for_test(&mut host),
        )
        .unwrap_err();
    assert_eq!(error.code, "analysis_snapshot_changed");
    assert!(error.retryable);
    host.snapshot_revision = 8;
    assert_eq!(
        cache
            .load(
                "/publication",
                false,
                &mut PluginContext::for_test(&mut host)
            )
            .unwrap()
            .commit_version,
        8
    );
    assert_eq!(host.snapshot_loads, 2);
}
