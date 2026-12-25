use super::*;
use std::sync::mpsc;

#[test]
fn embedding_counts_are_project_scoped_and_saving_is_not_completed() {
    let activity = Arc::new(WorkspaceActivity::default());
    let mut batch = activity.track_embeddings("/repo", 50);
    batch.advance(21);
    let entry = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap()
        .remove(0);
    assert_eq!(
        entry.progress,
        Some(ActivityProgress {
            completed: 21,
            total: 50
        })
    );
    assert_eq!(entry.status, ActivityStatus::Running);
    assert!(
        activity
            .wait_for_changes("/other", None, Duration::ZERO)
            .entries
            .unwrap()
            .is_empty()
    );
    batch.advance(29);
    batch.saving();
    let entry = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap()
        .remove(0);
    assert_eq!(entry.status, ActivityStatus::Running);
    assert_eq!(entry.detail.as_deref(), Some("Saving vectors"));
    batch.succeeded();
    drop(batch);
    assert_eq!(
        activity
            .wait_for_changes("/repo", None, Duration::ZERO)
            .entries
            .unwrap()[0]
            .status,
        ActivityStatus::Succeeded
    );
}

#[test]
fn failed_embedding_keeps_real_partial_count_and_retry_replaces_only_its_terminal_row() {
    let activity = Arc::new(WorkspaceActivity::default());
    activity.record(knowledge_entry("knowledge", "/repo"));
    let mut batch = activity.track_embeddings("/repo", 50);
    batch.advance(16);
    drop(batch);
    let entries = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap();
    assert_eq!(entries[0].status, ActivityStatus::Failed);
    assert_eq!(entries[0].progress.as_ref().unwrap().completed, 16);
    assert_eq!(
        entries[0].detail.as_deref(),
        Some("Embedding batch failed; will retry")
    );
    let _retry = activity.track_embeddings("/repo", 20);
    let entries = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().any(|entry| entry.id == "knowledge"));
    assert_eq!(
        entries[0].progress,
        Some(ActivityProgress {
            completed: 0,
            total: 20
        })
    );
}

#[test]
fn embedding_progress_wakes_existing_workspace_cursor() {
    let activity = Arc::new(WorkspaceActivity::default());
    let mut batch = activity.track_embeddings("/repo", 2);
    let before = activity.wait_for_changes("/repo", None, Duration::ZERO);
    batch.advance(1);
    let after = activity.wait_for_changes("/repo", Some(before.revision), Duration::ZERO);
    assert!(after.revision > before.revision);
    assert_eq!(
        after.entries.unwrap()[0]
            .progress
            .as_ref()
            .unwrap()
            .completed,
        1
    );
}

fn knowledge_entry(id: &str, project_root: &str) -> ActivityEntry {
    ActivityEntry {
        id: id.into(),
        project_root: Some(project_root.into()),
        title: "parse · src/parser.rs".into(),
        kind: ActivityKind::Knowledge,
        status: ActivityStatus::Queued,
        semantic_element_id: Some("function:parse".into()),
        document_id: None,
        detail: None,
        progress: None,
    }
}

#[test]
fn provider_ticket_keeps_queue_running_and_completion_distinct() {
    let activity = Arc::new(WorkspaceActivity::default());
    let ticket = activity.track_llm("builtin.assistant", "fake");
    let snapshot = activity.wait_for_changes("/repo", None, Duration::ZERO);
    let entry = &snapshot.entries.unwrap()[0];
    assert_eq!(entry.kind, ActivityKind::Assistant);
    assert_eq!(entry.status, ActivityStatus::Queued);
    ticket.started();
    let snapshot = activity.wait_for_changes("/repo", None, Duration::ZERO);
    assert_eq!(snapshot.entries.unwrap()[0].status, ActivityStatus::Running);
    ticket.finish(&Ok::<(), LlmFailure>(()));
    ticket.started();
    let snapshot = activity.wait_for_changes("/repo", None, Duration::ZERO);
    assert_eq!(
        snapshot.entries.unwrap()[0].status,
        ActivityStatus::Succeeded
    );
}

#[test]
fn project_filter_includes_global_calls_and_reports_no_change_without_history() {
    let activity = Arc::new(WorkspaceActivity::default());
    activity.record(knowledge_entry("a", "/a"));
    activity.record(knowledge_entry("b", "/b"));
    let _ticket = activity.track_llm("plugin.other", "fake");
    let snapshot = activity.wait_for_changes("/a", None, Duration::ZERO);
    assert_eq!(snapshot.entries.unwrap().len(), 2);
    let unchanged = activity.wait_for_changes("/a", Some(snapshot.revision), Duration::ZERO);
    assert!(unchanged.entries.is_none());
    let reset = activity.wait_for_changes("/a", Some(u64::MAX), Duration::ZERO);
    assert_eq!(reset.entries.unwrap().len(), 2);
}

#[test]
fn waiting_reader_wakes_on_lifecycle_change() {
    let activity = Arc::new(WorkspaceActivity::default());
    let (completed, received) = mpsc::channel();
    let reader = Arc::clone(&activity);
    let waiting = std::thread::spawn(move || {
        completed
            .send(reader.wait_for_changes("/repo", Some(0), Duration::from_secs(2)))
            .unwrap();
    });
    assert!(received.recv_timeout(Duration::from_millis(30)).is_err());
    activity.record(knowledge_entry("new", "/repo"));
    let snapshot = received.recv_timeout(Duration::from_secs(1)).unwrap();
    assert_eq!(snapshot.entries.unwrap()[0].id, "new");
    waiting.join().unwrap();
}

#[test]
fn terminal_history_is_bounded_without_evicting_active_work() {
    let activity = WorkspaceActivity::default();
    activity.record(knowledge_entry("active", "/repo"));
    for index in 0..FINISHED_HISTORY + 5 {
        let id = format!("finished-{index}");
        activity.record(knowledge_entry(&id, "/repo"));
        activity.update(&id, ActivityStatus::Succeeded, None);
    }
    let entries = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap();
    assert_eq!(entries.len(), FINISHED_HISTORY + 1);
    assert!(entries.iter().any(|entry| entry.id == "active"));
    assert!(!entries.iter().any(|entry| entry.id == "finished-0"));
    activity.update("active", ActivityStatus::Succeeded, None);
    let entries = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap();
    assert_eq!(entries.len(), FINISHED_HISTORY);
    assert_eq!(
        entries[0].id, "active",
        "a long-running call stays visible when it finishes"
    );
}

#[test]
fn failure_and_cancellation_remain_terminal() {
    let activity = Arc::new(WorkspaceActivity::default());
    let ticket = activity.track_llm("plugin.other", "fake");
    ticket.finish(&Err::<(), _>(LlmFailure::new(
        LlmFailureCode::Cancelled,
        "cancelled",
    )));
    ticket.finish(&Ok::<(), LlmFailure>(()));
    let failure = activity.track_llm("plugin.other", "fake");
    failure.finish(&Err::<(), _>(LlmFailure::new(
        LlmFailureCode::ProviderBusy,
        "full",
    )));
    let entries = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap();
    assert_eq!(entries[0].status, ActivityStatus::Failed);
    assert_eq!(entries[0].detail.as_deref(), Some("full"));
    assert_eq!(entries[1].status, ActivityStatus::Cancelled);
}

#[test]
fn dropping_unfinished_ticket_cancels_queued_and_running_entries() {
    let activity = Arc::new(WorkspaceActivity::default());
    let queued = activity.track_llm("app", "fake");
    let running = activity.track_llm("app", "fake");
    running.started();
    drop(queued);
    drop(running);
    let entries = activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap();
    assert!(
        entries
            .iter()
            .all(|entry| entry.status == ActivityStatus::Cancelled)
    );
    assert!(
        entries
            .iter()
            .all(|entry| entry.detail.as_deref() == Some("abandoned before completion"))
    );
}

#[test]
fn dropping_finished_ticket_preserves_completion() {
    let activity = Arc::new(WorkspaceActivity::default());
    let ticket = activity.track_llm("app", "fake");
    ticket.finish(&Ok::<(), LlmFailure>(()));
    drop(ticket);
    let entry = &activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap()[0];
    assert_eq!(entry.status, ActivityStatus::Succeeded);
    assert_eq!(entry.detail, None);
}

#[test]
fn start_callback_does_not_keep_ticket_alive() {
    let activity = Arc::new(WorkspaceActivity::default());
    let ticket = activity.track_llm("app", "fake");
    let _control = ticket.control(LlmExecutionControl::new(
        lumvise_resource_routing::InvocationControl::sixty_seconds(),
    ));
    drop(ticket);
    let entry = &activity
        .wait_for_changes("/repo", None, Duration::ZERO)
        .entries
        .unwrap()[0];
    assert_eq!(entry.status, ActivityStatus::Cancelled);
}

fn upload_entries(activity: &WorkspaceActivity, root: &str) -> Vec<ActivityEntry> {
    activity
        .wait_for_changes(root, None, Duration::ZERO)
        .entries
        .unwrap()
}

#[test]
fn upload_steps_wait_for_a_total_never_fall_and_read_100_only_when_finished() {
    let activity = Arc::new(WorkspaceActivity::default());
    let upload = activity.upload_started("/work/math");
    let entry = upload_entries(&activity, "/work/math").remove(0);
    assert_eq!(entry.id, upload);
    assert_eq!(entry.title, "Uploading math online");
    assert_eq!(entry.kind, ActivityKind::Upload);
    assert_eq!(entry.status, ActivityStatus::Running);
    assert_eq!(entry.progress, None);
    activity.upload_progress(&upload, 0, None);
    assert_eq!(upload_entries(&activity, "/work/math")[0].progress, None);
    activity.upload_progress(&upload, 5, Some(10));
    assert_eq!(
        upload_entries(&activity, "/work/math")[0].progress,
        Some(ActivityProgress {
            completed: 5,
            total: 10
        })
    );
    // The total grew to 11 and the step fell to 4/11, which is below 5/10, so the shown step holds.
    activity.upload_progress(&upload, 4, Some(11));
    assert_eq!(
        upload_entries(&activity, "/work/math")[0].progress,
        Some(ActivityProgress {
            completed: 5,
            total: 10
        })
    );
    activity.upload_progress(&upload, 6, Some(11));
    assert_eq!(
        upload_entries(&activity, "/work/math")[0].progress,
        Some(ActivityProgress {
            completed: 6,
            total: 11
        })
    );
    // Only the finish may show 100%.
    activity.upload_progress(&upload, 11, Some(11));
    assert_eq!(
        upload_entries(&activity, "/work/math")[0].progress,
        Some(ActivityProgress {
            completed: 6,
            total: 11
        })
    );
    activity.upload_finished(&upload, Ok(Vec::new()));
    let done = upload_entries(&activity, "/work/math").remove(0);
    assert_eq!(done.status, ActivityStatus::Succeeded);
    assert_eq!(done.detail, None);
}

#[test]
fn upload_failure_keeps_its_error_and_success_names_the_files_left_out() {
    let activity = Arc::new(WorkspaceActivity::default());
    let failing = activity.upload_started("/work/a");
    activity.upload_finished(
        &failing,
        Err("Upload to online project p failed: offline.".into()),
    );
    let failed = upload_entries(&activity, "/work/a").remove(0);
    assert_eq!(failed.status, ActivityStatus::Failed);
    assert_eq!(
        failed.detail.as_deref(),
        Some("Upload to online project p failed: offline.")
    );

    let succeeding = activity.upload_started("/work/b");
    let left_out: Vec<String> = (1..=12).map(|index| format!("big{index}.bin")).collect();
    activity.upload_finished(&succeeding, Ok(left_out));
    let done = upload_entries(&activity, "/work/b").remove(0);
    assert_eq!(done.status, ActivityStatus::Succeeded);
    assert_eq!(
        done.detail.as_deref(),
        Some(
            "Left out because they are too large for an online project: big1.bin, big2.bin, big3.bin, big4.bin, big5.bin, big6.bin, big7.bin, big8.bin, big9.bin, big10.bin and 2 more."
        )
    );
}

#[test]
fn each_upload_is_finished_only_by_its_own_handle_even_for_the_same_root() {
    let activity = Arc::new(WorkspaceActivity::default());
    let first = activity.upload_started("/work/a");
    let second = activity.upload_started("/work/a");
    // A rejected second attempt ends its own entry and must not end the running first upload.
    activity.upload_finished(
        &second,
        Err("Upload from \"/work/a\" is already running.".into()),
    );
    activity.upload_progress(&first, 2, Some(4));
    let entries = upload_entries(&activity, "/work/a");
    let shown_first = entries.iter().find(|entry| entry.id == first).unwrap();
    let shown_second = entries.iter().find(|entry| entry.id == second).unwrap();
    assert_eq!(shown_first.status, ActivityStatus::Running);
    assert_eq!(
        shown_first.progress,
        Some(ActivityProgress {
            completed: 2,
            total: 4
        })
    );
    assert_eq!(shown_second.status, ActivityStatus::Failed);
    assert!(upload_entries(&activity, "/work/c").is_empty());
}
