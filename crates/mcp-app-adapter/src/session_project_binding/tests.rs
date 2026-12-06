use super::*;

pub(crate) const PROJECT_A: &str = if cfg!(windows) {
    "C:/projects/a"
} else {
    "/projects/a"
};
const PROJECT_B: &str = if cfg!(windows) {
    "C:/projects/b"
} else {
    "/projects/b"
};
const PROJECT_CWD: &str = if cfg!(windows) {
    "C:/projects/cwd"
} else {
    "/projects/cwd"
};
const PROJECT_PREFIX: &str = if cfg!(windows) {
    "C:/projects/"
} else {
    "/projects/"
};

#[test]
fn online_project_selection_needs_no_local_directory() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding = SessionProjectBinding::with_registry(registry.clone(), None, None);
    binding.initialize().unwrap();
    let online = "lumvise://projects/22222222-2222-4222-8222-222222222222";
    binding.select(json!({"project_root": online})).unwrap();
    assert_eq!(
        binding.owner.lock().unwrap().project_root.as_deref(),
        Some(online)
    );
    assert_eq!(registry.records.lock().unwrap().len(), 2);
    assert!(
        binding
            .select(json!({"project_root": "lumvise://projects/../../local"}))
            .is_err()
    );
}

#[derive(Default)]
pub(crate) struct FakeProjectRegistry {
    pub(crate) generation: AtomicU64,
    records: Mutex<Vec<(String, String, McpInstanceStatus)>>,
    registered: Mutex<std::collections::HashSet<String>>,
    pub(crate) fail_register: AtomicBool,
    fail_ready: AtomicBool,
    fail_unavailable: AtomicBool,
    runtime_down: AtomicBool,
    hide_generation: AtomicBool,
}

impl ProjectRegistryPort for FakeProjectRegistry {
    fn connect_generation(&self, _context: &McpInvocationContext) -> Result<String, String> {
        if self.runtime_down.load(Ordering::Acquire) {
            return Err("fake runtime unavailable; expected a connected host".into());
        }
        Ok(self.generation.load(Ordering::Acquire).to_string())
    }

    fn runtime_generation(&self) -> Option<String> {
        if self.runtime_down.load(Ordering::Acquire) || self.hide_generation.load(Ordering::Acquire)
        {
            return None;
        }
        Some(self.generation.load(Ordering::Acquire).to_string())
    }
    fn runtime_ready(&self) -> bool {
        !self.runtime_down.load(Ordering::Acquire)
    }
    fn directory_exists(&self, path: &Path) -> bool {
        path.to_string_lossy().starts_with(PROJECT_PREFIX)
    }
    fn register(&self, id: &str, root: &str) -> Result<String, String> {
        if self.fail_register.swap(false, Ordering::AcqRel) {
            return Err("fake registration failed before applying".into());
        }
        self.registered.lock().unwrap().insert(id.into());
        self.records
            .lock()
            .unwrap()
            .push((id.into(), root.into(), McpInstanceStatus::Starting));
        Ok(self.generation.load(Ordering::Acquire).to_string())
    }
    fn heartbeat(&self, id: &str, root: &str, status: McpInstanceStatus) -> Result<(), String> {
        if !self.registered.lock().unwrap().contains(id) {
            return Err("fake heartbeat 404: instance not registered".into());
        }
        if status == McpInstanceStatus::Ready && self.fail_ready.load(Ordering::Acquire) {
            return Err("fake ready publication failed".into());
        }
        if status == McpInstanceStatus::Unavailable && self.fail_unavailable.load(Ordering::Acquire)
        {
            return Err("fake cleanup delivery failed".into());
        }
        self.records
            .lock()
            .unwrap()
            .push((id.into(), root.into(), status));
        Ok(())
    }
}

#[test]
fn live_binding_registers_again_after_runtime_restart() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding = SessionProjectBinding::with_registry(registry.clone(), None, None);
    binding.initialize().unwrap();
    binding.select(json!({"project_root":PROJECT_A})).unwrap();
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    registry.fail_register.store(true, Ordering::Release);
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    binding.select(json!({"project_root":PROJECT_A})).unwrap();
    assert!(
        registry
            .registered
            .lock()
            .unwrap()
            .contains(binding.connection_id())
    );
}

#[test]
fn same_runtime_rejection_does_not_reregister_a_connection() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding = SessionProjectBinding::with_registry(registry.clone(), None, None);
    binding.initialize().unwrap();
    binding.select(json!({"project_root":PROJECT_A})).unwrap();
    registry.registered.lock().unwrap().clear();
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    assert!(registry.registered.lock().unwrap().is_empty());
}

#[test]
fn renewal_recovers_the_selected_project_after_restart() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding = SessionProjectBinding::with_registry(registry.clone(), None, None);
    binding.initialize().unwrap();
    binding.select(json!({"project_root":PROJECT_A})).unwrap();
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    binding
        .owner
        .renew(&mut binding.owner.lock().unwrap())
        .unwrap();
    assert!(
        registry
            .registered
            .lock()
            .unwrap()
            .contains(binding.connection_id())
    );
    assert_eq!(
        binding.owner.lock().unwrap().project_root.as_deref(),
        Some(PROJECT_A)
    );
}

#[test]
fn registration_failure_before_apply_does_not_poison_retry_or_selection() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding = SessionProjectBinding::with_registry(registry.clone(), None, None);
    binding.initialize().unwrap();
    registry.fail_register.store(true, Ordering::Release);
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    let selected = binding.select(json!({"project_root":PROJECT_A})).unwrap();
    assert_eq!(selected["binding_status"], "ready");
    for malformed in [
        json!({}),
        json!({"project_root":3}),
        json!({"project_root":""}),
        json!({"project_root":"relative"}),
        json!({"project_root":PROJECT_B,"extra":true}),
    ] {
        assert!(binding.select(malformed).is_err());
        assert_eq!(
            binding.owner.lock().unwrap().project_root.as_deref(),
            Some(PROJECT_A)
        );
    }
    binding.select(json!({"project_root":null})).unwrap();
}

#[test]
fn tool_call_roots_bind_the_connection_until_an_explicit_selection() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding = SessionProjectBinding::with_registry(registry.clone(), None, None);
    let root = |binding: &SessionProjectBinding| binding.owner.lock().unwrap().project_root.clone();
    binding.observe(&json!({"project_root":PROJECT_A}));
    binding.initialize().unwrap();
    for ignored in [
        json!({}),
        json!({"project_root":"relative"}),
        json!({"project_root":"/missing"}),
        json!({"project_root":"/missing","input":{"query":"q"}}),
    ] {
        binding.observe(&ignored);
    }
    assert!(registry.records.lock().unwrap().is_empty());
    binding.observe(&json!({"project_root":PROJECT_A}));
    binding.observe(&json!({"project_root":PROJECT_A}));
    assert_eq!(
        registry.records.lock().unwrap().len(),
        2,
        "starting and ready once; a repeated root publishes nothing"
    );
    binding.observe(&json!({"input":{"project_root":PROJECT_B}}));
    assert_eq!(root(&binding).as_deref(), Some(PROJECT_B));
    binding.select(json!({"project_root":null})).unwrap();
    binding.observe(&json!({"project_root":PROJECT_A}));
    assert_eq!(
        root(&binding),
        None,
        "explicit selection outranks tool calls"
    );
}

#[test]
fn default_root_registers_on_connect_and_retries_once_the_app_answers() {
    let registry = Arc::new(FakeProjectRegistry::default());
    registry.runtime_down.store(true, Ordering::Release);
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), None, Some(PROJECT_CWD.into()));
    let root = |binding: &SessionProjectBinding| binding.owner.lock().unwrap().project_root.clone();
    let adopt = |binding: &SessionProjectBinding| {
        binding
            .owner
            .adopt_default(&mut binding.owner.lock().unwrap())
            .unwrap()
    };
    adopt(&binding);
    binding.initialize().unwrap();
    binding.observe(&json!({"project_root":PROJECT_A}));
    assert!(
        registry.records.lock().unwrap().is_empty(),
        "nothing is published before initialization or while the app is down"
    );
    registry.runtime_down.store(false, Ordering::Release);
    adopt(&binding);
    adopt(&binding);
    assert_eq!(root(&binding).as_deref(), Some(PROJECT_CWD));
    assert_eq!(registry.records.lock().unwrap().len(), 2);
    binding.observe(&json!({"project_root":PROJECT_A}));
    adopt(&binding);
    assert_eq!(root(&binding).as_deref(), Some(PROJECT_A));
    binding.select(json!({"project_root":null})).unwrap();
    adopt(&binding);
    assert_eq!(
        root(&binding),
        None,
        "an explicit unbind is never re-adopted"
    );
}

#[test]
fn failed_ready_ack_retries_heartbeat_without_registering_again() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding = SessionProjectBinding::with_registry(registry.clone(), None, None);
    binding.initialize().unwrap();
    registry.hide_generation.store(true, Ordering::Release);
    registry.fail_ready.store(true, Ordering::Release);
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    registry.hide_generation.store(false, Ordering::Release);
    let before = registry.records.lock().unwrap().len();
    assert!(
        binding
            .owner
            .renew(&mut binding.owner.lock().unwrap())
            .is_err()
    );
    assert_eq!(registry.records.lock().unwrap().len(), before);
    registry.fail_ready.store(false, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    assert_eq!(
        binding.select(json!({"project_root":PROJECT_A})).unwrap()["binding_status"],
        "ready"
    );
    assert_eq!(
        registry
            .records
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, status)| *status == McpInstanceStatus::Starting)
            .count(),
        1
    );
}

#[test]
fn close_is_sticky_even_when_cleanup_delivery_fails() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.fail_unavailable.store(true, Ordering::Release);
    binding.close();
    assert!(binding.initialize().is_err());
    assert!(binding.select(json!({"project_root":PROJECT_B})).is_err());
    assert!(
        binding
            .owner
            .renew(&mut binding.owner.lock().unwrap())
            .is_err()
    );
    drop(binding);
    assert_eq!(
        registry.records.lock().unwrap().len(),
        2,
        "only acknowledged starting/ready; failed cleanup relies on existing freshness"
    );
}

pub(crate) struct FakeBlockedProjectRegistry {
    delegate: FakeProjectRegistry,
    phase: McpInstanceStatus,
    pub(crate) block_next: AtomicBool,
    entered: std::sync::mpsc::Sender<()>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl FakeBlockedProjectRegistry {
    pub(crate) fn new(
        phase: McpInstanceStatus,
    ) -> (
        Arc<Self>,
        std::sync::mpsc::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, receive_entered) = std::sync::mpsc::channel();
        let (release, receive_release) = std::sync::mpsc::channel();
        (
            Arc::new(Self {
                delegate: FakeProjectRegistry::default(),
                phase,
                block_next: AtomicBool::new(false),
                entered,
                release: Mutex::new(receive_release),
            }),
            receive_entered,
            release,
        )
    }
    fn block_publication(&self, phase: McpInstanceStatus) {
        if phase == self.phase && self.block_next.swap(false, Ordering::AcqRel) {
            self.entered.send(()).unwrap();
            self.release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(5))
                .unwrap();
        }
    }
}

impl ProjectRegistryPort for FakeBlockedProjectRegistry {
    fn connect_generation(&self, context: &McpInvocationContext) -> Result<String, String> {
        self.delegate.connect_generation(context)
    }

    fn runtime_generation(&self) -> Option<String> {
        self.delegate.runtime_generation()
    }
    fn directory_exists(&self, path: &Path) -> bool {
        self.delegate.directory_exists(path)
    }
    fn register(&self, id: &str, root: &str) -> Result<String, String> {
        self.block_publication(McpInstanceStatus::Starting);
        self.delegate.register(id, root)
    }
    fn heartbeat(&self, id: &str, root: &str, status: McpInstanceStatus) -> Result<(), String> {
        self.block_publication(status.clone());
        self.delegate.heartbeat(id, root, status)
    }
}

#[test]
fn registration_receipt_captures_generation_even_when_readiness_probe_is_missing() {
    let registry = Arc::new(FakeProjectRegistry::default());
    registry.hide_generation.store(true, Ordering::Release);
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.hide_generation.store(false, Ordering::Release);
    registry.registered.lock().unwrap().clear();
    // Learning a previously hidden generation must not revive a revoked session.
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    assert_eq!(registry.records.lock().unwrap().len(), 2);
    registry.generation.store(1, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    assert_eq!(registry.records.lock().unwrap().len(), 4);
}

#[test]
fn initialized_while_app_is_down_adopts_default_on_first_tool_after_startup() {
    let registry = Arc::new(FakeProjectRegistry::default());
    registry.runtime_down.store(true, Ordering::Release);
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), None, Some(PROJECT_CWD.into()));
    binding.initialize().unwrap();
    registry.generation.store(1, Ordering::Release);
    registry.runtime_down.store(false, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    let records = registry.records.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(
        (&records[0].1, &records[0].2),
        (&PROJECT_CWD.to_string(), &McpInstanceStatus::Starting)
    );
    assert_eq!(records[1].2, McpInstanceStatus::Ready);
}

#[test]
fn failed_recovery_keeps_observed_project_instead_of_readopting_launch_directory() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), None, Some(PROJECT_CWD.into()));
    binding.initialize().unwrap();
    binding.observe(&json!({"project_root":PROJECT_A}));
    let before = registry.records.lock().unwrap().len();
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    registry.fail_register.store(true, Ordering::Release);
    assert!(binding.ensure_bound(&tool_context()).is_err());
    binding
        .owner
        .adopt_default(&mut binding.owner.lock().unwrap())
        .unwrap();
    binding.ensure_bound(&tool_context()).unwrap();
    let records = registry.records.lock().unwrap();
    assert_eq!(records.len(), before + 2);
    assert!(
        records[before..]
            .iter()
            .all(|(_, root, _)| root == PROJECT_A)
    );
}

#[test]
fn missing_saved_generation_recovers_an_existing_root_instead_of_skipping_it() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    binding.owner.lock().unwrap().runtime_generation = None;
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    assert_eq!(registry.records.lock().unwrap().len(), 4);
    assert!(
        registry
            .registered
            .lock()
            .unwrap()
            .contains(binding.connection_id())
    );
}

#[test]
fn failed_restart_registration_remains_pending_for_the_next_renewal() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    registry.fail_register.store(true, Ordering::Release);
    assert!(binding.ensure_bound(&tool_context()).is_err());
    assert!(!binding.owner.lock().unwrap().ready);
    assert_eq!(
        binding.owner.lock().unwrap().runtime_generation.as_deref(),
        Some("0")
    );
    binding
        .owner
        .renew(&mut binding.owner.lock().unwrap())
        .unwrap();
    assert_eq!(registry.records.lock().unwrap().len(), 4);
    assert!(
        registry
            .registered
            .lock()
            .unwrap()
            .contains(binding.connection_id())
    );
}

#[test]
fn failed_restart_heartbeat_remains_pending_without_reviving_same_runtime_revocation() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    registry.fail_ready.store(true, Ordering::Release);
    assert!(binding.ensure_bound(&tool_context()).is_err());
    assert!(!binding.owner.lock().unwrap().ready);
    registry.fail_ready.store(false, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    assert_eq!(registry.records.lock().unwrap().len(), 4);
    registry.registered.lock().unwrap().clear();
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    assert_eq!(registry.records.lock().unwrap().len(), 4);
}

#[test]
fn revocation_after_registration_but_before_ready_ack_never_reregisters() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    registry.fail_ready.store(true, Ordering::Release);
    assert!(binding.ensure_bound(&tool_context()).is_err());
    registry.registered.lock().unwrap().clear();
    registry.fail_ready.store(false, Ordering::Release);
    assert!(binding.ensure_bound(&tool_context()).is_err());
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    assert!(binding.select(json!({"project_root":PROJECT_B})).is_err());
    assert_eq!(registry.records.lock().unwrap().len(), 3);
    assert!(registry.registered.lock().unwrap().is_empty());
}

#[test]
fn changing_or_unbinding_after_restart_never_republishes_the_retired_project() {
    for next in [json!(PROJECT_B), Value::Null] {
        let registry = Arc::new(FakeProjectRegistry::default());
        let binding =
            SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
        binding.initialize().unwrap();
        registry.registered.lock().unwrap().clear();
        registry.generation.store(1, Ordering::Release);
        let selected = binding.select(json!({"project_root":next})).unwrap();
        assert_eq!(selected["project_root"], next);
        assert!(
            registry.records.lock().unwrap()[2..]
                .iter()
                .all(|(_, root, _)| root == PROJECT_B)
        );
        binding.ensure_bound(&tool_context()).unwrap();
        assert_eq!(binding.owner.lock().unwrap().ready, next.is_string());
    }
}

#[test]
fn transient_missing_probe_preserves_generation_and_explicit_selection_during_recovery() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.hide_generation.store(true, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    assert_eq!(registry.records.lock().unwrap().len(), 2);
    registry.hide_generation.store(false, Ordering::Release);
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    binding.observe(&json!({"project_root":PROJECT_B}));
    binding.ensure_bound(&tool_context()).unwrap();
    assert!(
        registry
            .records
            .lock()
            .unwrap()
            .iter()
            .all(|(_, root, _)| root == PROJECT_A)
    );
}

#[test]
fn first_tool_resolves_restart_when_the_nonblocking_probe_is_missing() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    registry.hide_generation.store(true, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    let records = registry.records.lock().unwrap();
    assert_eq!(records.len(), 4);
    assert_eq!(records[2].2, McpInstanceStatus::Starting);
    assert_eq!(records[3].2, McpInstanceStatus::Ready);
}

#[test]
fn missing_probe_never_revives_a_same_runtime_revocation() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.hide_generation.store(true, Ordering::Release);
    registry.registered.lock().unwrap().clear();
    // Dispatch must leave authorization to the host, without another registration.
    binding.ensure_bound(&tool_context()).unwrap();
    assert!(binding.select(json!({"project_root":PROJECT_A})).is_err());
    assert!(registry.registered.lock().unwrap().is_empty());
    assert_eq!(registry.records.lock().unwrap().len(), 2);
}

#[test]
fn unavailable_runtime_keeps_the_binding_pending_for_the_next_tool() {
    let registry = Arc::new(FakeProjectRegistry::default());
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.runtime_down.store(true, Ordering::Release);
    assert!(binding.ensure_bound(&tool_context()).is_err());
    registry.registered.lock().unwrap().clear();
    registry.generation.store(1, Ordering::Release);
    registry.runtime_down.store(false, Ordering::Release);
    binding.ensure_bound(&tool_context()).unwrap();
    assert_eq!(registry.records.lock().unwrap().len(), 4);
}

#[test]
fn closed_binding_retires_delayed_registration_without_publishing_ready() {
    let (registry, entered, release) = FakeBlockedProjectRegistry::new(McpInstanceStatus::Starting);
    registry.block_next.store(true, Ordering::Release);
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    std::thread::scope(|scope| {
        let initialization = scope.spawn(|| binding.initialize());
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        binding.close();
        release.send(()).unwrap();
        assert!(initialization.join().unwrap().is_err());
    });
    drop(binding);
    let records = registry.delegate.records.lock().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].2, McpInstanceStatus::Starting);
    assert_eq!(records[1].2, McpInstanceStatus::Unavailable);
}

#[test]
fn tool_observation_does_not_wait_for_a_registry_heartbeat() {
    let (registry, entered, release) = FakeBlockedProjectRegistry::new(McpInstanceStatus::Ready);
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.block_next.store(true, Ordering::Release);
    std::thread::scope(|scope| {
        let heartbeat = scope.spawn(|| binding.select(json!({"project_root":PROJECT_A})));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let (finished, observed) = std::sync::mpsc::channel();
        let observed_binding = &binding;
        let observation = scope.spawn(move || {
            observed_binding.observe(&json!({"project_root":PROJECT_A}));
            finished.send(()).unwrap();
        });
        let completed = observed.recv_timeout(Duration::from_millis(200));
        release.send(()).unwrap();
        heartbeat.join().unwrap().unwrap();
        observation.join().unwrap();
        assert!(
            completed.is_ok(),
            "tool observation waited for registry I/O"
        );
    });
    let records = registry.delegate.records.lock().unwrap();
    assert!(!records.is_empty());
    assert!(records.iter().all(|(_, root, _)| root == PROJECT_A));
}

#[test]
fn delayed_heartbeat_and_queued_selection_cannot_revive_closed_binding() {
    let (registry, entered, release) = FakeBlockedProjectRegistry::new(McpInstanceStatus::Ready);
    let binding =
        SessionProjectBinding::with_registry(registry.clone(), Some(PROJECT_A.into()), None);
    binding.initialize().unwrap();
    registry.block_next.store(true, Ordering::Release);
    std::thread::scope(|scope| {
        let heartbeat = scope.spawn(|| binding.select(json!({"project_root":PROJECT_A})));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let selection = scope.spawn(|| binding.select(json!({"project_root":PROJECT_B})));
        binding.close();
        release.send(()).unwrap();
        assert!(heartbeat.join().unwrap().is_err());
        assert!(selection.join().unwrap().is_err());
    });
    drop(binding);
    let records = registry.delegate.records.lock().unwrap();
    assert_eq!(records.last().unwrap().2, McpInstanceStatus::Unavailable);
    assert!(records.iter().all(|(_, root, _)| root == PROJECT_A));
}

fn tool_context() -> McpInvocationContext {
    McpInvocationContext::with_timeout(
        "presence",
        "owner",
        "session",
        None,
        Duration::from_secs(60),
    )
}

#[cfg(unix)]
#[test]
fn symlinked_project_roots_resolve_to_the_indexed_canonical_root() {
    let folder = tempfile::tempdir().unwrap();
    let real = folder.path().join("real");
    std::fs::create_dir(&real).unwrap();
    let link = folder.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let canonical = std::fs::canonicalize(&real).unwrap();
    let canonical = canonical.to_str().unwrap();
    assert_eq!(
        parse_selection(&json!({"project_root": link.to_str().unwrap()})).unwrap(),
        Some(canonical.to_owned())
    );
    let mut nested = json!({"input": {"project_root": link.to_str().unwrap()}});
    canonicalize_argument_roots(&mut nested);
    assert_eq!(nested["input"]["project_root"], canonical);
    let online = "lumvise://projects/22222222-2222-4222-8222-222222222222";
    assert_eq!(canonical_project_root(online), online);
    assert_eq!(canonical_project_root("/missing/root"), "/missing/root");
}
