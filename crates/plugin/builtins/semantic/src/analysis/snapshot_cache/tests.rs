use super::*;
use lumvise_plugin_sdk::HostCallTransport;
use serde_json::Value;

struct PublishingHost {
    revisions: VecDeque<i64>,
    snapshot_revisions: VecDeque<i64>,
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
                let snapshot_revision = self.snapshot_revisions.pop_front().unwrap();
                Ok(
                    json!({"project_root":"/publication", "commit_version":snapshot_revision,
                    "published_at":"now", "elements":[], "relationships":[],
                    "artifacts":[{"revision":snapshot_revision}]}),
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
        revisions: VecDeque::from([7, 7, 8, 8]),
        snapshot_revisions: VecDeque::from([7, 8, 8]),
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
        snapshot_revisions: VecDeque::from([7, 8]),
        snapshot_loads: 0,
    };
    let mut cache = SnapshotCache {
        entries: VecDeque::new(),
    };
    let snapshot = cache
        .load(
            "/publication",
            false,
            &mut PluginContext::for_test(&mut host),
        )
        .unwrap();
    assert_eq!(snapshot.commit_version, 8);
    assert_eq!(snapshot.artifacts, vec![json!({"revision":8})]);
    let cached = cache
        .load(
            "/publication",
            false,
            &mut PluginContext::for_test(&mut host),
        )
        .unwrap();
    assert!(Arc::ptr_eq(&snapshot, &cached));
    assert_eq!(host.snapshot_loads, 2);
}

#[test]
fn publication_keeps_moving_returns_retryable_error_after_two_retries() {
    let mut host = PublishingHost {
        revisions: VecDeque::from([7, 8, 9, 10]),
        snapshot_revisions: VecDeque::from([7, 8, 9]),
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
    assert_eq!(
        error.message,
        "snapshot `/publication` at revision 9; expected project `/publication` at current commit_version 10; retry analysis"
    );
    assert_eq!(host.snapshot_loads, 3);
    assert!(cache.entries.is_empty());
}

#[test]
fn live_search_keeps_its_first_read_when_another_publication_lands_and_reloads_next_time() {
    let mut host = PublishingHost {
        // One watermark read before each load; a commit lands while the first load runs.
        revisions: VecDeque::from([7, 8]),
        snapshot_revisions: VecDeque::from([7, 8]),
        snapshot_loads: 0,
    };
    let mut cache = SnapshotCache {
        entries: VecDeque::new(),
    };
    for expected in [7, 8] {
        let snapshot = cache
            .load(
                "/publication",
                true,
                &mut PluginContext::for_test(&mut host),
            )
            .unwrap();
        assert_eq!(snapshot.commit_version, expected);
    }
    assert_eq!(host.snapshot_loads, 2);
}
