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
            "project_structure_revision" => {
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

fn empty_cache() -> SnapshotCache {
    SnapshotCache {
        projects: Mutex::default(),
    }
}

#[test]
fn publication_during_load_cannot_leave_an_older_view_cached() {
    let mut host = PublishingHost {
        revisions: VecDeque::from([7, 7, 8]),
        snapshot_revisions: VecDeque::from([7, 8, 8]),
        snapshot_loads: 0,
    };
    let cache = empty_cache();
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
fn a_load_keeps_its_first_read_when_another_publication_lands_and_reloads_next_time() {
    for live_search in [true, false] {
        let mut host = PublishingHost {
            // One watermark read before each load; a commit lands while the first load runs.
            revisions: VecDeque::from([7, 8]),
            snapshot_revisions: VecDeque::from([7, 8]),
            snapshot_loads: 0,
        };
        let cache = empty_cache();
        for expected in [7, 8] {
            let snapshot = cache
                .load(
                    "/publication",
                    live_search,
                    &mut PluginContext::for_test(&mut host),
                )
                .unwrap();
            assert_eq!(snapshot.commit_version, expected);
            assert_eq!(snapshot.artifacts, vec![json!({"revision":expected})]);
        }
        assert_eq!(host.snapshot_loads, 2);
    }
}

#[test]
fn a_view_stays_cached_while_commits_leave_the_projects_structure_unchanged() {
    let mut host = PublishingHost {
        // The view is newer than the project's last structure change, until one lands at 10.
        revisions: VecDeque::from([7, 7, 10]),
        snapshot_revisions: VecDeque::from([9, 11]),
        snapshot_loads: 0,
    };
    let cache = empty_cache();
    let versions = [(); 3].map(|()| {
        cache
            .load(
                "/publication",
                false,
                &mut PluginContext::for_test(&mut host),
            )
            .unwrap()
            .commit_version
    });
    assert_eq!(versions, [9, 9, 11]);
    assert_eq!(host.snapshot_loads, 2);
}

#[test]
fn a_snapshot_of_another_project_is_rejected() {
    let mut host = PublishingHost {
        revisions: VecDeque::from([7]),
        snapshot_revisions: VecDeque::from([7]),
        snapshot_loads: 0,
    };
    let error = empty_cache()
        .load("/other", false, &mut PluginContext::for_test(&mut host))
        .unwrap_err();
    assert_eq!(error.code, "analysis_snapshot_changed");
}
