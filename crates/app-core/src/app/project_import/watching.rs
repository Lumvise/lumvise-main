//! Owns recursive file subscriptions and per-root refresh scheduling.
//! The background driver calls `run`; polling consults only successful subscriptions.
use super::settings::{ProjectWatchSettings, project_settings};
use super::*;
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::sync::{
    RwLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

pub(super) const FILE_WATCH_DEBOUNCE: Duration = Duration::from_secs(2);
const WATCH_SAFETY_RESCAN: Duration = Duration::from_secs(3600);
/// Steady writes and refreshes that could not run wait no longer than polling would.
const WATCH_MAX_WAIT: Duration = Duration::from_secs(10);
const WATCH_SETTINGS_SYNC: Duration = Duration::from_secs(1);
const WATCH_TICK: Duration = Duration::from_millis(50);

struct WatchedProject {
    _subscription: RecommendedWatcher,
    source: FilesystemProjectSource,
    /// First and latest change since the last refresh.
    pending: Option<(Instant, Instant)>,
    next_safety_scan: Instant,
}

pub(crate) struct ProjectFileWatchSet {
    projects: BTreeMap<String, WatchedProject>,
    failed: BTreeSet<String>,
    sender: mpsc::Sender<(String, notify::Result<Event>)>,
    receiver: mpsc::Receiver<(String, notify::Result<Event>)>,
}

impl Default for ProjectFileWatchSet {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            projects: BTreeMap::new(),
            failed: BTreeSet::new(),
            sender,
            receiver,
        }
    }
}

impl ProjectFileWatchSet {
    pub(super) fn sync(&mut self, settings: &[ProjectWatchSettings], now: Instant) {
        let enabled: BTreeSet<_> = settings
            .iter()
            .filter(|project| project.watch_files)
            .map(|project| project.project_root.clone())
            .collect();
        self.projects.retain(|root, _| enabled.contains(root));
        self.failed.retain(|root| enabled.contains(root));
        for root in enabled {
            if self.projects.contains_key(&root) || self.failed.contains(&root) {
                continue;
            }
            match self.subscribe(&root, now) {
                Ok(project) => {
                    self.projects.insert(root, project);
                }
                Err(error) => self.fail_watch(root, error),
            }
        }
    }

    fn subscribe(&self, root: &str, now: Instant) -> Result<WatchedProject, String> {
        let source = FilesystemProjectSource::open(root).map_err(|error| error.to_string())?;
        let sender = self.sender.clone();
        let event_root = root.to_owned();
        let mut subscription = notify::recommended_watcher(move |event| {
            let _ = sender.send((event_root.clone(), event));
        })
        .map_err(|error| error.to_string())?;
        subscription
            .watch(source.root(), RecursiveMode::Recursive)
            .map_err(|error| error.to_string())?;
        Ok(WatchedProject {
            _subscription: subscription,
            source,
            pending: None,
            // Changes made while nothing watched the folder send no event.
            next_safety_scan: now,
        })
    }

    pub(crate) fn watched_roots(&self) -> BTreeSet<String> {
        self.projects.keys().cloned().collect()
    }

    fn fail_watch(&mut self, root: String, error: String) {
        tracing::warn!(event = "project_watch_failed", project_root = root, %error,
            "file watch unavailable; falling back to 10 second polling");
        self.projects.remove(&root);
        self.failed.insert(root);
    }

    fn collect_events(&mut self, now: Instant) {
        while let Ok((root, event)) = self.receiver.try_recv() {
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    self.fail_watch(root, error.to_string());
                    continue;
                }
            };
            let Some(project) = self.projects.get_mut(&root) else {
                continue;
            };
            if !project.source.root().is_dir() {
                self.fail_watch(
                    root,
                    "watched root disappeared; expected an existing directory".into(),
                );
                continue;
            }
            if event_needs_refresh(project, &event) {
                let first = project.pending.map_or(now, |(first, _)| first);
                project.pending = Some((first, now));
            }
        }
    }

    /// `refresh` returns false when it could not scan the project and must run again.
    pub(crate) fn refresh_due(&mut self, now: Instant, mut refresh: impl FnMut(&str) -> bool) {
        self.collect_events(now);
        for (root, project) in &mut self.projects {
            if project.pending.is_none_or(|(first, latest)| {
                now.duration_since(latest) < FILE_WATCH_DEBOUNCE
                    && now.duration_since(first) < WATCH_MAX_WAIT
            }) && now < project.next_safety_scan
            {
                continue;
            }
            project.pending = None;
            let wait = if refresh(root) {
                WATCH_SAFETY_RESCAN
            } else {
                WATCH_MAX_WAIT
            };
            project.next_safety_scan = now + wait;
        }
    }
}

fn event_needs_refresh(project: &WatchedProject, event: &Event) -> bool {
    if matches!(event.kind, EventKind::Access(_)) {
        return false;
    }
    if event.need_rescan() {
        return true;
    }
    event.paths.iter().any(|path| {
        let directory = path.is_dir() || matches!(event.kind, EventKind::Remove(notify::event::RemoveKind::Folder));
        project.source.ignores_event_path(path, directory).map(|ignored| !ignored)
            .unwrap_or_else(|error| {
                tracing::warn!(event = "project_watch_ignore_failed", path = %path.display(), %error);
                true
            })
    })
}

pub(crate) fn run(
    app: &AppCore,
    shutdown: &AtomicBool,
    active: &RwLock<BTreeSet<String>>,
    mut watches: ProjectFileWatchSet,
) {
    let mut next_sync = Instant::now();
    while !shutdown.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= next_sync {
            sync_current(app, &mut watches);
            next_sync = now + WATCH_SETTINGS_SYNC;
        }
        watches.collect_events(now);
        if let Ok(mut active) = active.write() {
            *active = watches.watched_roots();
        }
        if super::super::plugin_background_driver::project_refresh_ready(app).unwrap_or(false) {
            watches.refresh_due(now, |root| refresh_local_project(app, root));
        }
        std::thread::sleep(WATCH_TICK);
    }
}

pub(crate) fn sync_current(app: &AppCore, watches: &mut ProjectFileWatchSet) {
    match project_settings(app) {
        Ok(settings) => watches.sync(&settings, Instant::now()),
        Err(error) => tracing::warn!(event = "project_watch_sync_failed", %error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steady_changes_and_skipped_refreshes_wait_at_most_ten_seconds() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let project = root.to_str().unwrap().to_owned();
        let start = Instant::now();
        let mut watches = ProjectFileWatchSet::default();
        watches.projects.insert(
            project.clone(),
            WatchedProject {
                // Watches nothing: this test sends its own events and moves its own clock.
                _subscription: notify::recommended_watcher(|_| {}).unwrap(),
                source: FilesystemProjectSource::open(&root).unwrap(),
                pending: None,
                next_safety_scan: start,
            },
        );
        let mut refreshed_at = |seconds: std::ops::Range<u64>, edited: bool, scanned: bool| {
            seconds
                .filter(|second| {
                    if edited {
                        let event = Event::new(EventKind::Any).add_path(root.join("a.rs"));
                        watches.sender.send((project.clone(), Ok(event))).unwrap();
                    }
                    let mut refreshed = false;
                    watches.refresh_due(start + Duration::from_secs(*second), |_| {
                        refreshed = true;
                        scanned
                    });
                    refreshed
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            refreshed_at(0..1, false, true),
            [0],
            "a new watch scans once"
        );
        assert_eq!(refreshed_at(1..23, true, true), [11, 22]);
        assert!(refreshed_at(23..60, false, false).is_empty());
        assert!(refreshed_at(60..61, true, false).is_empty());
        assert_eq!(refreshed_at(61..90, false, false), [62, 72, 82]);
    }
}
