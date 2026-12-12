use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use super::*;

#[test]
fn sync_admission_reserves_the_last_pipeline_slot_for_foreground() {
    let admission = Arc::new(PluginInvocationAdmission::new(4, 2));
    let first_context = context("background-first", PluginInvocationClass::Background);
    let registry = ExportConcurrencyRegistry::new();
    let first_background = admission
        .admit(
            "plugin",
            "background.first",
            &first_context,
            &registry,
            Duration::from_secs(2),
        )
        .expect("first background admitted");

    let (started_tx, started_rx) = mpsc::channel();
    let (permit_tx, permit_rx) = mpsc::channel();
    let waiting_admission = Arc::clone(&admission);
    let background_waiter = thread::spawn(move || {
        let context = context("background-second", PluginInvocationClass::Background);
        let registry = ExportConcurrencyRegistry::new();
        started_tx.send(()).expect("waiting start signal");
        let permit = waiting_admission
            .admit(
                "plugin",
                "background.second",
                &context,
                &registry,
                Duration::from_secs(2),
            )
            .expect("second background admitted after foreground work");
        permit_tx.send(permit).expect("send background permit");
    });
    started_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("background waiter started");
    wait_for_background_queue(&admission, 1);

    let foreground_context = context("foreground", PluginInvocationClass::Foreground);
    let foreground = admission
        .admit(
            "plugin",
            "foreground",
            &foreground_context,
            &registry,
            Duration::from_secs(2),
        )
        .expect("foreground takes the reserved slot");
    let snapshot = admission.snapshot("plugin").expect("admission snapshot");
    assert_eq!((snapshot.queued, snapshot.background_queued), (1, 1));
    assert_eq!(snapshot.foreground_queued, 0);

    drop(first_background);
    drop(foreground);
    let second_background = permit_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("background progresses after capacity is free");
    drop(second_background);
    background_waiter.join().expect("background waiter joined");
}

#[tokio::test]
async fn async_admission_reserves_the_last_pipeline_slot_for_foreground() {
    let admission = Arc::new(PluginInvocationAdmission::new(4, 2));
    let registry = ExportConcurrencyRegistry::new();
    let first_context = context("async-background-first", PluginInvocationClass::Background);
    let first_background = admission
        .admit_async(
            "plugin",
            "background.first",
            &first_context,
            &registry,
            Duration::from_secs(2),
        )
        .await
        .expect("first background admitted");

    let waiting_admission = Arc::clone(&admission);
    let background_waiter = tokio::spawn(async move {
        let context = context("async-background-second", PluginInvocationClass::Background);
        let registry = ExportConcurrencyRegistry::new();
        waiting_admission
            .admit_async(
                "plugin",
                "background.second",
                &context,
                &registry,
                Duration::from_secs(2),
            )
            .await
    });
    wait_for_background_queue_async(&admission, 1).await;

    let foreground_context = context("async-foreground", PluginInvocationClass::Foreground);
    let foreground = admission
        .admit_async(
            "plugin",
            "foreground",
            &foreground_context,
            &registry,
            Duration::from_secs(2),
        )
        .await
        .expect("foreground takes the reserved slot");
    let snapshot = admission.snapshot("plugin").expect("admission snapshot");
    assert_eq!((snapshot.queued, snapshot.background_queued), (1, 1));
    assert_eq!(snapshot.foreground_queued, 0);

    drop(first_background);
    drop(foreground);
    let second_background = background_waiter
        .await
        .expect("background waiter joined")
        .expect("background progresses after capacity is free");
    drop(second_background);
}

#[tokio::test]
async fn single_pipeline_slot_still_admits_background_work() {
    let admission = PluginInvocationAdmission::new(2, 1);
    let background_context = context("single-slot-background", PluginInvocationClass::Background);
    let registry = ExportConcurrencyRegistry::new();

    let _permit = admission
        .admit_async(
            "plugin",
            "background.only",
            &background_context,
            &registry,
            Duration::from_secs(1),
        )
        .await
        .expect("single-slot background progress");
    let snapshot = admission.snapshot("plugin").expect("admission snapshot");
    assert!(snapshot.executing);
    assert_eq!(snapshot.queued, 0);
}

fn context(id: &str, class: PluginInvocationClass) -> PluginInvocationContext {
    PluginInvocationContext::new(
        id,
        "test-owner",
        class,
        Instant::now() + Duration::from_secs(2),
    )
}

fn wait_for_background_queue(admission: &PluginInvocationAdmission, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if admission
            .snapshot("plugin")
            .expect("admission snapshot")
            .background_queued
            == expected
        {
            return;
        }
        assert!(Instant::now() < deadline, "background did not queue");
        thread::yield_now();
    }
}

async fn wait_for_background_queue_async(admission: &PluginInvocationAdmission, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if admission
            .snapshot("plugin")
            .expect("admission snapshot")
            .background_queued
            == expected
        {
            return;
        }
        assert!(Instant::now() < deadline, "background did not queue");
        tokio::task::yield_now().await;
    }
}
