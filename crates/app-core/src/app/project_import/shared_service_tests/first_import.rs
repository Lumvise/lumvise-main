//! A first import over the publication limit arrives in several saves from one scan.
use super::*;

const PUBLICATION_CAP: usize = 15_000;
const FUNCTIONS_PER_FILE: usize = 4_500;
const FILES: [&str; 4] = ["deep/er/a.rs", "deep/b.rs", "deep/er/c.rs", "z.rs"];

/// Four files of which only three fit one save; the first calls the last.
fn large_checkout() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(root.path().join("deep/er")).unwrap();
    for (index, file) in FILES.iter().enumerate() {
        let next = (index + 1) % FILES.len();
        let mut source = format!("fn start_{index}() {{ start_{next}(); }}\n");
        for number in 1..FUNCTIONS_PER_FILE {
            source.push_str(&format!("fn f_{index}_{number}() {{}}\n"));
        }
        std::fs::write(root.path().join(file), source).unwrap();
    }
    root
}

/// Runs an action at the first request that follows the first complete save.
struct BetweenSaves<F> {
    semantic: Arc<SemanticImportPublisher>,
    saved: AtomicBool,
    action: F,
}

impl<F: Fn() -> Result<(), HostCapabilityError> + Send + Sync> ImportPublicationPort
    for BetweenSaves<F>
{
}

impl<F: Fn() -> Result<(), HostCapabilityError> + Send + Sync> HostPluginInvoker
    for BetweenSaves<F>
{
    fn invoke_plugin(&self, request: HostPluginInvocation) -> Result<Value, HostCapabilityError> {
        let ingestion = request.export_id == INGEST_EXPORT_ID;
        if ingestion && self.saved.load(Ordering::Acquire) {
            (self.action)()?;
        }
        let output = self.semantic.invoke_plugin(request)?;
        if ingestion && output["ingestion_status"] == "completed" {
            self.saved.store(true, Ordering::Release);
        }
        Ok(output)
    }
}

fn between_saves<F: Fn() -> Result<(), HostCapabilityError> + Send + Sync>(
    host: &SharedImportHost,
    action: F,
) -> Arc<BetweenSaves<F>> {
    Arc::new(BetweenSaves {
        semantic: host.publisher.clone(),
        saved: AtomicBool::new(false),
        action,
    })
}

fn large_host(local: Arc<LocalPersistence>) -> SharedImportHost {
    let host = SharedImportHost::new(local, "client");
    host.capture_lightweight_ingestion();
    host
}

fn pages(host: &SharedImportHost) -> Vec<IngestionPageEvidence> {
    let boundary = host.publisher.boundary.lock().unwrap();
    boundary.lightweight_pages.clone().unwrap()
}

fn unfinished(host: &SharedImportHost) -> bool {
    let check =
        crate::app::resource_routing::import_unfinished(host.local.clone(), host.local.clone());
    check(PROJECT).unwrap()
}

/// Every element is there, has its parent, and each file still calls the next one.
fn assert_complete(host: &SharedImportHost) {
    assert!(!unfinished(host));
    let selected = host.selected();
    let names: std::collections::BTreeMap<_, _> = selected
        .elements
        .iter()
        .map(|element| (element.semantic_element_id.as_str(), element.name.as_str()))
        .collect();
    for (index, file) in FILES.iter().enumerate() {
        let stored = selected
            .elements
            .iter()
            .filter(|element| element.path == *file && element.element_kind == "function")
            .count();
        assert_eq!(stored, FUNCTIONS_PER_FILE, "{file}");
        let (from, to) = (
            format!("start_{index}"),
            format!("start_{}", (index + 1) % FILES.len()),
        );
        let called = selected.connections.iter().any(|edge| {
            let edge = &edge.relationship;
            edge.label == "calls"
                && names.get(edge.source_element_id.as_str()) == Some(&from.as_str())
                && names.get(edge.target_element_id.as_str()) == Some(&to.as_str())
        });
        assert!(called, "{from} calls {to}");
    }
    for element in &selected.elements {
        if let Some(parent) = &element.parent_element_id {
            assert!(names.contains_key(parent.as_str()), "{}", element.path);
        }
    }
}

#[test]
fn a_large_first_import_arrives_in_parts_from_one_scan() {
    let root = large_checkout();
    let host = large_host(Arc::new(LocalPersistence::in_memory().unwrap()));
    let late = root.path().join("late.rs");
    let publisher = between_saves(&host, move || {
        std::fs::write(&late, "fn late() {}\n").unwrap();
        Ok(())
    });
    let service = host.app.plugin_host_services.project_import_service();
    let mut input = json!({"folderPath":root.path(),"projectRoot":PROJECT});
    let deadline = Instant::now() + Duration::from_secs(60);
    let result = loop {
        assert!(Instant::now() < deadline, "import fixture failed to settle");
        let progress = service
            .import_folder(input.clone(), &import_context(), publisher.clone())
            .unwrap();
        if progress["phase"] == "completed" {
            break progress["result"].clone();
        }
        assert_ne!(progress["phase"], "failed", "{progress}");
        if publisher.saved.load(Ordering::Acquire) {
            assert_eq!(progress["canCancel"], false, "a part is already stored");
        }
        input["importId"] = progress["importId"].clone();
    };

    let mut saves = std::collections::BTreeMap::<String, (usize, BTreeSet<String>)>::new();
    let mut order = vec![];
    for page in pages(&host) {
        if !order.contains(&page.operation_id) {
            order.push(page.operation_id.clone());
        }
        let save = saves.entry(page.operation_id).or_default();
        save.0 += page.element_count;
        save.1.extend(page.element_paths);
    }
    assert!(order.len() > 1);
    assert!(
        saves
            .values()
            .all(|(elements, _)| *elements <= PUBLICATION_CAP)
    );
    for folder in ["deep", "deep/er"] {
        assert!(saves[&order[0]].1.contains(folder), "{folder} goes first");
    }
    let sent: usize = saves.values().map(|(elements, _)| elements).sum();
    assert_eq!(
        result["elementsUpserted"].as_u64(),
        Some(sent as u64),
        "{result}"
    );
    assert_complete(&host);
    let has_late = |host: &SharedImportHost| {
        let mut elements = host.selected().elements.into_iter();
        elements.any(|element| element.path == "late.rs")
    };
    assert!(!has_late(&host), "the parts must not read the folder again");
    host.import(root.path()).unwrap();
    assert!(has_late(&host), "the next import must notice the change");
}

#[test]
fn a_first_import_interrupted_between_parts_continues_after_a_restart() {
    let root = large_checkout();
    let local = Arc::new(LocalPersistence::in_memory().unwrap());
    let host = large_host(local.clone());
    let stop = between_saves(&host, || {
        Err(HostCapabilityError::new(
            "project.import",
            "stopped",
            "the app stopped",
            true,
        ))
    });
    drive_import(&host, root.path(), stop).unwrap_err();
    let stored: BTreeSet<_> = pages(&host)
        .into_iter()
        .flat_map(|page| page.element_paths)
        .filter(|path| path.ends_with(".rs"))
        .collect();
    assert!(!stored.is_empty() && stored.len() < FILES.len());
    assert!(unfinished(&host), "an upload must wait for the rest");
    drop(host);

    let restarted = large_host(local);
    restarted.import(root.path()).unwrap();
    assert_complete(&restarted);
}
