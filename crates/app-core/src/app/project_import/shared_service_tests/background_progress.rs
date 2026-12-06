use super::*;

#[test]
fn background_driver_completes_an_accepted_import_without_polls() {
    let host = SharedImportHost::new(Arc::new(LocalPersistence::in_memory().unwrap()), "client");
    let root = checkout();
    let service = host.app.plugin_host_services.project_import_service();
    let input = json!({"folderPath":root.path(),"projectRoot":PROJECT});
    let admitted = service
        .import_folder(input.clone(), &import_context(), host.publisher.clone())
        .unwrap();
    let completed = drive_background_until_published(&host);
    assert!(
        completed,
        "background driver never completed the unpolled import"
    );
    let mut observation = input;
    observation["importId"] = admitted["importId"].clone();
    observation["statusOnly"] = json!(true);
    let status = service
        .import_folder(observation, &import_context(), host.publisher.clone())
        .unwrap();
    assert_eq!(status["phase"], "completed", "{status}");
    assert_eq!(status["importId"], admitted["importId"]);
    assert!(
        host.selected()
            .elements
            .iter()
            .any(|element| element.path == "a.rs")
    );
    println!(
        "no continuation polls: phase={}, selected source contains a.rs",
        status["phase"]
    );
}

fn drive_background_until_published(host: &SharedImportHost) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        crate::app::plugin_background_driver::refresh_ready_local_projects(
            &host.app,
            &std::sync::RwLock::new(BTreeSet::new()),
        )
        .unwrap();
        if host
            .publisher
            .boundary
            .lock()
            .unwrap()
            .logs
            .iter()
            .any(|log| log["status"] == "completed")
        {
            return true;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    false
}
