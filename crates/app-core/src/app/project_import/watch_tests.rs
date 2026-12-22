//! Exercises the UI route, portable settings store, real OS watchers and polling selection.
use super::*;
use lumvise_db_core::{LocalPersistence, SemanticElement, SemanticPersistence};
use lumvise_frontend_core::FrontendCore;
use lumvise_neural_core::LlmProviderRegistry;
use std::thread;
use watching::ProjectFileWatchSet;

struct IndexedWatchFixture {
    _directory: tempfile::TempDir,
    persistence: Arc<LocalPersistence>,
    app: AppCore,
    roots: [String; 2],
}

impl IndexedWatchFixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().canonicalize().unwrap();
        let roots = ["A", "B"].map(|name| base.join(name).to_str().unwrap().to_owned());
        let persistence = Arc::new(LocalPersistence::in_memory().unwrap());
        for root in &roots {
            std::fs::create_dir(root).unwrap();
            let element: SemanticElement = serde_json::from_value(json!({
                "project_root": root, "semantic_element_id": format!("{root}#source"),
                "semantic_source_id": "fixture", "path": "source.rs", "element_kind": "file",
                "name": "source.rs", "lifecycle": "active", "metadata": {}
            }))
            .unwrap();
            persistence
                .execute(
                    SemanticOperation::SyncStructure {
                        project_root: root.clone(),
                        elements: vec![element],
                        relationships: vec![],
                    },
                    &InvocationControl::sixty_seconds(),
                )
                .unwrap();
        }
        let app = Self::open_app(persistence.clone());
        Self {
            _directory: directory,
            persistence,
            app,
            roots,
        }
    }

    fn open_app(persistence: Arc<LocalPersistence>) -> AppCore {
        let app = AppCore::new(
            persistence.clone(),
            persistence,
            FrontendCore::default(),
            LlmProviderRegistry::empty(),
        );
        app.install_bridge_credential_store(Arc::default()).unwrap();
        app
    }

    fn toggle(&self, index: usize, enabled: bool) {
        let (status, body) = self.app.route_app_bridge_request(
            "POST",
            settings::ENDPOINT,
            BTreeMap::new(),
            serde_json::to_vec(&json!({"projectRoot":self.roots[index], "watchFiles":enabled}))
                .unwrap(),
        );
        assert_eq!(status, 200, "{body}");
    }

    fn sync(&self, watches: &mut ProjectFileWatchSet) {
        watching::sync_current(&self.app, watches);
    }
}

#[derive(Default)]
struct FakeProjectRefresh {
    roots: Vec<String>,
}

impl FakeProjectRefresh {
    fn refresh(&mut self, root: &str) {
        self.roots.push(root.into());
    }

    fn observe(&mut self, watches: &mut ProjectFileWatchSet, duration: Duration) {
        let until = Instant::now() + duration;
        while Instant::now() < until {
            watches.refresh_due(Instant::now(), |root| {
                self.refresh(root);
                true
            });
            thread::sleep(Duration::from_millis(20));
        }
    }
}

#[test]
fn real_watch_debounces_only_enabled_root_while_other_root_keeps_polling() {
    let fixture = IndexedWatchFixture::new();
    fixture.toggle(1, false);
    let mut watches = ProjectFileWatchSet::default();
    fixture.sync(&mut watches);
    let mut refreshes = FakeProjectRefresh::default();
    refreshes.observe(&mut watches, Duration::from_millis(400));
    assert_eq!(
        refreshes.roots,
        [fixture.roots[0].clone()],
        "a new watch scans once for changes nobody saw"
    );
    refreshes.roots.clear();
    for round in 0..3 {
        for root in &fixture.roots {
            std::fs::write(
                Path::new(root).join("source.rs"),
                format!("fn edited_{round}() {{}}\n"),
            )
            .unwrap();
        }
        refreshes.observe(&mut watches, Duration::from_millis(400));
        assert!(
            refreshes.roots.is_empty(),
            "refresh before the 2 second quiet period: {:?}",
            refreshes.roots
        );
    }
    refreshes.observe(&mut watches, Duration::from_secs(4));
    assert_eq!(refreshes.roots, [fixture.roots[0].clone()]);
    refreshes.observe(&mut watches, Duration::from_secs(3));
    assert_eq!(
        refreshes.roots,
        [fixture.roots[0].clone()],
        "idle period caused another refresh"
    );
    let mut polled = FakeProjectRefresh::default();
    refresh_local_projects(&fixture.app, &watches.watched_roots(), |root| {
        polled.refresh(root)
    })
    .unwrap();
    assert_eq!(polled.roots, [fixture.roots[1].clone()]);
}

#[test]
fn project_boolean_defaults_on_and_round_trips_through_store() {
    let fixture = IndexedWatchFixture::new();
    assert!(
        settings::project_settings(&fixture.app)
            .unwrap()
            .iter()
            .all(|project| project.watch_files)
    );
    fixture.toggle(1, false);
    let reopened = IndexedWatchFixture::open_app(fixture.persistence.clone());
    let restored = settings::project_settings(&reopened).unwrap();
    assert!(
        restored
            .iter()
            .find(|project| project.project_root == fixture.roots[0])
            .unwrap()
            .watch_files
    );
    assert!(
        !restored
            .iter()
            .find(|project| project.project_root == fixture.roots[1])
            .unwrap()
            .watch_files
    );
    fixture.toggle(1, true);
    assert!(
        settings::project_settings(&reopened)
            .unwrap()
            .iter()
            .all(|project| project.watch_files)
    );
}

#[test]
fn project_boolean_changes_watch_set_live() {
    let fixture = IndexedWatchFixture::new();
    let mut watches = ProjectFileWatchSet::default();
    fixture.sync(&mut watches);
    assert_eq!(
        watches.watched_roots(),
        BTreeSet::from(fixture.roots.clone())
    );
    fixture.toggle(1, false);
    fixture.sync(&mut watches);
    assert_eq!(
        watches.watched_roots(),
        BTreeSet::from([fixture.roots[0].clone()]),
        "expected a working native filesystem watch"
    );
    fixture.toggle(0, false);
    fixture.toggle(1, true);
    fixture.sync(&mut watches);
    assert_eq!(
        watches.watched_roots(),
        BTreeSet::from([fixture.roots[1].clone()])
    );
    let mut refreshes = FakeProjectRefresh::default();
    refreshes.observe(&mut watches, Duration::from_millis(100));
    refreshes.roots.clear();
    std::fs::write(
        Path::new(&fixture.roots[0]).join("disabled.rs"),
        "fn a() {}",
    )
    .unwrap();
    std::fs::write(Path::new(&fixture.roots[1]).join("enabled.rs"), "fn b() {}").unwrap();
    refreshes.observe(&mut watches, Duration::from_secs(4));
    assert_eq!(refreshes.roots, [fixture.roots[1].clone()]);
}

#[test]
fn watched_roots_rescan_hourly_and_removed_roots_leave_the_watch_set() {
    let fixture = IndexedWatchFixture::new();
    fixture.toggle(1, false);
    let mut watches = ProjectFileWatchSet::default();
    let now = Instant::now();
    watches.sync(&settings::project_settings(&fixture.app).unwrap(), now);
    let refreshes: Vec<_> = [0, 1, 3599, 3600]
        .into_iter()
        .filter(|second| {
            let mut refreshed = false;
            watches.refresh_due(now + Duration::from_secs(*second), |_| {
                refreshed = true;
                true
            });
            refreshed
        })
        .collect();
    assert_eq!(refreshes, [0, 3600]);
    fixture
        .persistence
        .execute(
            SemanticOperation::SyncStructure {
                project_root: fixture.roots[0].clone(),
                elements: vec![],
                relationships: vec![],
            },
            &InvocationControl::sixty_seconds(),
        )
        .unwrap();
    fixture.sync(&mut watches);
    assert!(watches.watched_roots().is_empty());
}

#[test]
fn failed_watch_falls_back_to_polling_and_bad_ui_input_is_rejected() {
    let fixture = IndexedWatchFixture::new();
    fixture.toggle(1, false);
    std::fs::remove_dir(&fixture.roots[0]).unwrap();
    let mut watches = ProjectFileWatchSet::default();
    fixture.sync(&mut watches);
    let mut polled = FakeProjectRefresh::default();
    refresh_local_projects(&fixture.app, &watches.watched_roots(), |root| {
        polled.refresh(root)
    })
    .unwrap();
    assert_eq!(
        polled.roots.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from(fixture.roots.clone())
    );
    for body in [
        json!({"projectRoot":fixture.roots[1], "watchFiles":"true"}),
        json!({"projectRoot":"/missing", "watchFiles":true}),
        json!({"projectRoot":fixture.roots[1], "watchFiles":true, "extra":true}),
    ] {
        let (status, _) = fixture.app.route_app_bridge_request(
            "POST",
            settings::ENDPOINT,
            BTreeMap::new(),
            serde_json::to_vec(&body).unwrap(),
        );
        assert_eq!(status, 400);
    }
    let request = HttpRequest {
        method: "GET".into(),
        path: settings::ENDPOINT.into(),
        native_interaction: false,
        query: BTreeMap::new(),
        authorization: None,
        body: vec![],
    };
    assert_eq!(
        settings::response(&fixture.app, &request).status,
        "401 Unauthorized"
    );
}

#[test]
fn real_watch_ignores_generated_files_and_nested_ignore_rules() {
    let fixture = IndexedWatchFixture::new();
    let root = Path::new(&fixture.roots[0]);
    std::fs::create_dir(root.join("target")).unwrap();
    std::fs::create_dir(root.join("src")).unwrap();
    std::fs::write(root.join("src/.lumignore"), "skip.rs\n").unwrap();
    fixture.toggle(1, false);
    let mut watches = ProjectFileWatchSet::default();
    fixture.sync(&mut watches);
    let mut refreshes = FakeProjectRefresh::default();
    // FSEvents may deliver the setup writes above late; drain them before counting.
    refreshes.observe(&mut watches, Duration::from_secs(3));
    refreshes.roots.clear();
    std::fs::write(root.join("target/built.rs"), "generated").unwrap();
    std::fs::write(root.join("src/skip.rs"), "ignored").unwrap();
    refreshes.observe(&mut watches, Duration::from_secs(4));
    assert!(
        refreshes.roots.is_empty(),
        "ignored events refreshed {:?}",
        refreshes.roots
    );
    std::fs::write(root.join("src/kept.rs"), "fn kept() {}").unwrap();
    refreshes.observe(&mut watches, Duration::from_secs(4));
    assert_eq!(refreshes.roots, [fixture.roots[0].clone()]);
}
