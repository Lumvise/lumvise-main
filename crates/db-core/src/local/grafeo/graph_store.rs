use super::element_lookup::SemanticElementLookup;
use super::graph_reads::{ActiveCheck, CommittedGraph, GrafeoResult};
use super::path_index::ElementPathIndex;
use crate::local::grafeo::indexed_graph::{IndexedGraph, ScannedEntries};
use crate::{
    DbError, Result, SemanticElement, SemanticGraphProjection, SemanticGraphProjectionRequest,
};
use grafeo::{EdgeId, NodeId, Session, Value as GrafeoValue};
use grafeo_common::utils::error::TransactionError;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};

/// Owns the shared graph state; dropping it waits for any background checkpoint.
pub(crate) struct GraphStore(Arc<GraphState>);

pub(crate) struct GraphState {
    /// Lets a commit hand its background checkpoint an owning handle.
    weak_self: Weak<GraphState>,
    /// Set by the lazy initializer (or at construction); replaced when loaded data is released.
    database: RwLock<Option<Arc<IndexedGraph>>>,
    loaded_data: Mutex<LoadedData>,
    initializer: Option<GraphInitializer>,
    /// True once every startup step has finished; the fast path never locks.
    ready: AtomicBool,
    init_gate: Mutex<()>,
    /// Lets the initializer's own graph calls re-enter without deadlocking.
    init_owner: Mutex<Option<ThreadId>>,
    graph_gate: RwLock<()>,
    write_admission: Mutex<()>,
    structure_sync: Mutex<()>,
    /// Even values represent a stable graph snapshot; an odd value means a
    /// writer owns the gate. A conditional writer validates the exact even
    /// value before it opens its Grafeo transaction.
    revision: AtomicU64,
    /// SQL remains authoritative; live graph searches must not acquire its writer connection.
    published_watermark: RwLock<Option<(i64, String)>>,
    // Search/path caches depend on semantic nodes, not artifact/vector writes.
    element_revision: AtomicU64,
    committed_semantic_entities: AtomicUsize,
    /// Node + edge count taken after the last successful checkpoint; counting
    /// scans the graph, so it is never refreshed per commit.
    graph_entities: AtomicUsize,
    automatic_checkpoint: Mutex<AutomaticCheckpoint>,
    last_checkpoint_error: Mutex<Option<String>>,
    work: GraphWork,
    projection_cache: Mutex<VecDeque<CachedProjection>>,
    project_roots_cache: Mutex<Option<(u64, Vec<String>)>>,
    element_lookup: Mutex<SemanticElementLookup>,
    path_index: Mutex<ElementPathIndex>,
    revision_path_index: Mutex<ElementPathIndex>,
    /// A Grafeo commit whose SQL publication failed leaves graph bytes ahead
    /// of the SQL revision; stable reads stay closed until recovery establishes
    /// the original durable outcome.
    semantic_publication_failure: Mutex<Option<String>>,
}

/// Startup steps that run once, on the first graph access.
///
/// `open` loads the graph file (replay, compaction, indexes) while holding the
/// startup lock. `after_open` runs the remaining startup work (checkpoint,
/// vector-generation expiry) against the opened store; its own graph calls
/// re-enter on the initializing thread.
///
/// Failure is not sticky: the error goes to the caller that triggered the
/// initializer, an opened graph is kept, and the next graph access retries
/// whatever step has not completed. Both steps are idempotent.
pub(crate) struct GraphInitializer {
    pub(crate) open: Box<dyn Fn() -> Result<IndexedGraph> + Send + Sync>,
    pub(crate) after_open: Box<dyn Fn(&GraphStore) -> Result<()> + Send + Sync>,
    /// Opens the same file again after its loaded data was released; no startup work.
    pub(crate) reopen: Box<dyn Fn(ScannedEntries) -> Result<IndexedGraph> + Send + Sync>,
}

/// When the graph was last used and last checked; decides when its loaded data is released.
struct LoadedData {
    last_access: Instant,
    last_check: Instant,
}

/// Grafeo keeps every block it reads until the file closes, so touching a few thousand old
/// revision rows holds gigabytes. Past this size the next access after a quiet moment reopens.
/// Grafeo reports about half of what these many small values really occupy.
const RELEASE_ABOVE_BYTES: usize = 512 << 20;
const RELEASE_AFTER_QUIET: Duration = Duration::from_secs(1);
/// How long a release waits for operations that already use the graph.
const RELEASE_USERS_WAIT: Duration = Duration::from_secs(1);
const RELEASE_INTERVAL: Duration = Duration::from_secs(300);

/// Lets `GraphState::read` surface a failed lazy open through the caller's own `Result`.
pub(crate) trait GraphReadOutcome {
    fn graph_unavailable(error: DbError) -> Self;
}

impl<T> GraphReadOutcome for Result<T> {
    fn graph_unavailable(error: DbError) -> Self {
        Err(error)
    }
}

/// One node naming the last commit the graph contains. Startup compares it with an unfinished
/// SQL commit; like the commit itself, it is either completely in the graph or not at all.
const PUBLICATION_MARKER: &str = "PublicationMarker";
const MARKED_COMMIT: &str = "commit_version";

/// Reads the marker node and the last commit the graph contains.
pub(crate) fn publication_marker(graph: &IndexedGraph) -> Result<Option<(NodeId, i64)>> {
    let snapshot = graph.committed_snapshot()?;
    let nodes = snapshot
        .nodes_by_label(PUBLICATION_MARKER, snapshot.view())
        .db()?;
    let [node] = nodes.as_slice() else {
        return match nodes.len() {
            0 => Ok(None),
            count => Err(DbError::invalid_value(
                count.to_string(),
                "at most one publication marker in the graph",
            )),
        };
    };
    let version = snapshot
        .node_property_batch(&nodes, &MARKED_COMMIT.into(), snapshot.view())
        .db()?
        .into_iter()
        .next()
        .flatten()
        .and_then(|value| value.as_int64())
        .ok_or_else(|| {
            DbError::invalid_value(
                "missing commit version",
                "a publication marker that names its commit",
            )
        })?;
    Ok(Some((*node, version)))
}

const SEMANTIC_ENTITIES_PER_CHECKPOINT: usize = 1_000;
const CHECKPOINT_GRAPH_FRACTION: usize = 10;
const PROJECTION_CACHE_CAPACITY: usize = 8;

/// At most one automatic checkpoint runs at a time, on this background thread.
#[derive(Default)]
struct AutomaticCheckpoint {
    running: bool,
    handle: Option<JoinHandle<()>>,
}

fn checkpoint_threshold(graph_entities: usize) -> usize {
    (graph_entities / CHECKPOINT_GRAPH_FRACTION).max(SEMANTIC_ENTITIES_PER_CHECKPOINT)
}

struct CachedProjection {
    commit_version: i64,
    request: SemanticGraphProjectionRequest,
    projection: SemanticGraphProjection,
}

pub(crate) struct VersionedGraphPlan<'graph, T> {
    revision: u64,
    value: T,
    reserved: Option<WriterReservation<'graph>>,
}

/// Lets no one else write until it is used or dropped. It also holds the graph: opening a released
/// one again would write itself.
pub(crate) struct WriterReservation<'graph> {
    admission: MutexGuard<'graph, ()>,
    _graph: Arc<IndexedGraph>,
}

pub(crate) enum ConditionalGraphWrite<T> {
    Applied(T),
    Stale,
}

/// Result of work performed after a Grafeo transaction has committed while the
/// graph writer gate is still held.
pub(crate) enum GraphPostCommit<T> {
    Completed(T),
    RolledBack(DbError),
    Failed(DbError),
}

pub(super) enum GraphTransactionCompletion<T> {
    Committed(T),
    RolledBack(DbError),
    Uncertain(DbError),
}

#[cfg(test)]
impl<T> GraphTransactionCompletion<T> {
    fn into_result(self) -> Result<T> {
        match self {
            Self::Committed(value) => Ok(value),
            Self::RolledBack(error) | Self::Uncertain(error) => Err(error),
        }
    }
}

#[derive(Default)]
struct GraphWork {
    #[cfg(test)]
    project_root_nodes_scanned: AtomicUsize,
    #[cfg(test)]
    gate_find_nodes_by_property: AtomicUsize,
    #[cfg(test)]
    stable_read_attempts: AtomicUsize,
    #[cfg(test)]
    publication_attempts: AtomicUsize,
    #[cfg(test)]
    checkpoint_probe: Mutex<Option<CheckpointProbe>>,
    #[cfg(test)]
    checkpoints_started: AtomicUsize,
    #[cfg(test)]
    graph_opens: AtomicUsize,
}

#[cfg(test)]
struct CheckpointProbe {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[cfg(test)]
pub(crate) struct GraphGateWork {
    pub(crate) find_nodes_by_property: usize,
    pub(crate) stable_read_attempts: usize,
}

impl<'graph, T> VersionedGraphPlan<'graph, T> {
    pub(crate) fn value(&self) -> &T {
        &self.value
    }

    pub(crate) fn into_parts(self) -> (u64, T, Option<WriterReservation<'graph>>) {
        (self.revision, self.value, self.reserved)
    }
}

pub(crate) struct GraphTransaction<'graph> {
    _database: &'graph IndexedGraph,
    session: Session,
    semantic_node_ids: RefCell<BTreeMap<String, NodeId>>,
    semantic_labels: RefCell<HashMap<NodeId, bool>>,
    elements_changed: Cell<bool>,
    /// Mutated node IDs feed the existing path indexes only after a successful commit.
    path_mutations: RefCell<HashSet<u64>>,
    path_deletions: RefCell<HashSet<u64>>,
    #[cfg(test)]
    work: &'graph GraphWork,
}

impl GraphStore {
    /// Wraps an already-open graph; no lazy initialization remains.
    #[cfg(test)]
    pub(crate) fn new(database: impl Into<IndexedGraph>) -> Self {
        Self::build(Some(database.into()), None)
    }

    /// Defers every startup step to the first graph access.
    pub(crate) fn lazy(initializer: GraphInitializer) -> Self {
        Self::build(None, Some(initializer))
    }

    fn build(database: Option<IndexedGraph>, initializer: Option<GraphInitializer>) -> Self {
        let ready = database.is_some();
        Self(Arc::new_cyclic(|weak_self| GraphState {
            weak_self: weak_self.clone(),
            database: RwLock::new(database.map(Arc::new)),
            loaded_data: Mutex::new(LoadedData {
                last_access: Instant::now(),
                last_check: Instant::now(),
            }),
            initializer,
            ready: AtomicBool::new(ready),
            init_gate: Mutex::new(()),
            init_owner: Mutex::new(None),
            graph_gate: RwLock::new(()),
            write_admission: Mutex::new(()),
            structure_sync: Mutex::new(()),
            revision: AtomicU64::new(0),
            published_watermark: RwLock::new(None),
            element_revision: AtomicU64::new(0),
            committed_semantic_entities: AtomicUsize::new(0),
            graph_entities: AtomicUsize::new(0),
            automatic_checkpoint: Mutex::new(AutomaticCheckpoint::default()),
            last_checkpoint_error: Mutex::new(None),
            projection_cache: Mutex::new(VecDeque::with_capacity(PROJECTION_CACHE_CAPACITY)),
            project_roots_cache: Mutex::new(None),
            element_lookup: Mutex::new(SemanticElementLookup::default()),
            path_index: Mutex::new(ElementPathIndex::default()),
            revision_path_index: Mutex::new(ElementPathIndex::revision_headers()),
            semantic_publication_failure: Mutex::new(None),
            work: GraphWork::default(),
        }))
    }
}

impl std::ops::Deref for GraphStore {
    type Target = GraphState;

    fn deref(&self) -> &GraphState {
        &self.0
    }
}

impl Drop for GraphStore {
    fn drop(&mut self) {
        self.0.join_automatic_checkpoint();
    }
}

impl GraphState {
    pub(crate) fn remember_published_commit(&self, version: i64, published_at: String) {
        *self
            .published_watermark
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((version, published_at));
    }

    pub(crate) fn published_graph_watermark(&self) -> Result<(i64, String)> {
        self.published_watermark
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or_else(|| {
                DbError::invalid_value(
                    "missing graph publication watermark",
                    "initialized LocalPersistence",
                )
            })
    }

    #[cfg(test)]
    pub(crate) fn publication_attempts(&self) -> usize {
        self.work.publication_attempts.load(Ordering::Acquire)
    }
    // One full diff at a time: concurrent planners otherwise repeatedly invalidate
    // each other. Readers still use the independent graph gate.
    pub(crate) fn lock_structure_sync(
        &self,
        control: &lumvise_resource_routing::InvocationControl,
    ) -> Result<std::sync::MutexGuard<'_, ()>> {
        loop {
            crate::local::persistence::verify_control(control)?;
            match self.structure_sync.try_lock() {
                Ok(guard) => return Ok(guard),
                Err(std::sync::TryLockError::Poisoned(error)) => return Ok(error.into_inner()),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(5))
                }
            }
        }
    }

    pub(crate) fn read<R: GraphReadOutcome>(&self, read: impl FnOnce(&IndexedGraph) -> R) -> R {
        match self.snapshot() {
            Ok(graph) => read(graph.as_ref()),
            Err(error) => R::graph_unavailable(error),
        }
    }

    /// Reads a fixture graph for plain values; an open failure there is a test bug.
    #[cfg(test)]
    pub(crate) fn read_open<R>(&self, read: impl FnOnce(&IndexedGraph) -> R) -> R {
        read(self.snapshot().expect("fixture graph opens").as_ref())
    }

    /// Returns the open graph, running the startup initializer on first use.
    pub(crate) fn snapshot(&self) -> Result<Arc<IndexedGraph>> {
        if !self.ready.load(Ordering::Acquire) {
            self.initialize()?;
        }
        if self.release_due() {
            self.schedule_maintenance(Self::run_release);
        }
        match self.current() {
            Some(graph) => Ok(graph),
            // Reopening failed after a release; the initializer opens the file again.
            None => {
                self.initialize()?;
                Ok(self.opened())
            }
        }
    }

    fn current(&self) -> Option<Arc<IndexedGraph>> {
        self.database
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// For paths that can only run after a graph access already initialized the store.
    fn opened(&self) -> Arc<IndexedGraph> {
        self.current()
            .expect("graph accessed before its initializer opened it")
    }

    fn release_due(&self) -> bool {
        let mut loaded = lock_ignoring_poison(&self.loaded_data);
        let quiet = loaded.last_access.elapsed() >= RELEASE_AFTER_QUIET;
        loaded.last_access = Instant::now();
        let due = quiet && loaded.last_check.elapsed() >= RELEASE_INTERVAL;
        if due {
            loaded.last_check = Instant::now();
        }
        due
    }

    /// Closes and reopens the graph file when more than `above_bytes` are loaded and nobody
    /// uses the graph; otherwise a later quiet access tries again. Committed data is durable
    /// before this runs, so a failure costs only the reopen, which the next access repeats.
    pub(crate) fn release_loaded_data(&self, above_bytes: usize) -> bool {
        let Some(initializer) = &self.initializer else {
            return false;
        };
        let loaded_bytes = self
            .current()
            .map_or(0, |graph| graph.memory_usage().total_bytes);
        if loaded_bytes <= above_bytes {
            return false;
        }
        // Closing writes the same checkpoint, but it can take half a minute, during which only
        // this one lets readers continue, and on a full disk the open graph would be lost.
        // It also fails for an uncertain publication, which only the startup recovery resolves.
        if let Err(error) = self.checkpoint_published_graph(false) {
            tracing::warn!(target: "db-core::graph", event = "graph_release_skipped", %error);
            return false;
        }
        // Held across close and open: new accesses wait here instead of seeing a closed graph.
        let mut slot = self
            .database
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(graph) = slot.take() else {
            return false;
        };
        // Background work reads almost all the time, so a single attempt would rarely succeed.
        let waiting = Instant::now();
        while Arc::strong_count(&graph) > 1 && waiting.elapsed() < RELEASE_USERS_WAIT {
            std::thread::sleep(Duration::from_millis(5));
        }
        let graph = match Arc::try_unwrap(graph) {
            Ok(graph) => graph,
            Err(in_use) => {
                *slot = Some(in_use);
                tracing::info!(target: "db-core::graph", event = "graph_release_skipped", reason = "in_use");
                return false;
            }
        };
        let started = Instant::now();
        #[cfg(test)]
        self.work.graph_opens.fetch_add(1, Ordering::SeqCst);
        let reopened = graph.close_for_reopen().and_then(&initializer.reopen);
        let success = reopened.is_ok();
        tracing::info!(target: "db-core::graph", event = "graph_loaded_data_released", loaded_bytes,
            elapsed_ms = started.elapsed().as_millis() as u64, success);
        match reopened {
            Ok(graph) => *slot = Some(Arc::new(graph)),
            Err(error) => {
                tracing::error!(target: "db-core::graph", event = "graph_reopen_failed", %error);
                self.ready.store(false, Ordering::Release);
            }
        }
        success
    }

    fn initialize(&self) -> Result<()> {
        let current = std::thread::current().id();
        if *lock_ignoring_poison(&self.init_owner) == Some(current) {
            return Ok(());
        }
        let _gate = lock_ignoring_poison(&self.init_gate);
        if self.ready.load(Ordering::Acquire) {
            return Ok(());
        }
        let initializer = self
            .initializer
            .as_ref()
            .expect("an unready graph store has an initializer");
        *lock_ignoring_poison(&self.init_owner) = Some(current);
        let result = self.run_initializer(initializer);
        *lock_ignoring_poison(&self.init_owner) = None;
        result?;
        self.ready.store(true, Ordering::Release);
        Ok(())
    }

    fn run_initializer(&self, initializer: &GraphInitializer) -> Result<()> {
        if self.current().is_none() {
            #[cfg(test)]
            self.work.graph_opens.fetch_add(1, Ordering::SeqCst);
            let database = (initializer.open)()?;
            *self
                .database
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(database));
            lock_ignoring_poison(&self.loaded_data).last_check = Instant::now();
        }
        let state = self
            .weak_self
            .upgrade()
            .expect("graph state is alive while it initializes");
        (initializer.after_open)(&GraphStore(state))
    }

    #[cfg(test)]
    pub(crate) fn graph_opens(&self) -> usize {
        self.work.graph_opens.load(Ordering::SeqCst)
    }

    pub(super) fn search_element_candidates(
        &self,
        project_root: Option<&str>,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SemanticElement>> {
        self.read(|graph| {
            let revision = self.element_revision.load(Ordering::Acquire);
            let ids = self
                .element_lookup
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .select(graph, revision, project_root, query, limit)?;
            super::graph_rows::selective_current_elements(graph, &ids, project_root, false)
        })
    }

    /// Requires the caller's stable graph lease so count and records share a revision.
    pub(super) fn scope_element_count(
        &self,
        graph: &IndexedGraph,
        project_root: &str,
        include_inactive: bool,
    ) -> Result<usize> {
        self.element_lookup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .scope_count(
                graph,
                self.element_revision.load(Ordering::Acquire),
                project_root,
                include_inactive,
            )
    }

    /// Materializes a complete read while graph writers are excluded.
    ///
    /// The callback must return owned data. The graph gate is released before
    /// the result is handed to callers. A failed cross-store publication also
    /// closes this seam until recovery establishes a coherent graph/SQL snapshot.
    pub(crate) fn stable_read<R>(
        &self,
        read: impl FnOnce(&IndexedGraph) -> Result<R>,
    ) -> Result<R> {
        let database = self.snapshot()?;
        let wait_started = Instant::now();
        #[cfg(test)]
        self.work
            .stable_read_attempts
            .fetch_add(1, Ordering::Relaxed);
        let _reader = self
            .graph_gate
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        metrics::histogram!("lumvise_db_writer_gate_wait_seconds", "gate" => "graph")
            .record(wait_started.elapsed().as_secs_f64());
        self.require_coherent_publication()?;
        read(database.as_ref())
    }

    /// Materializes a long, complete read without holding up writers and the readers behind them.
    ///
    /// The first attempt runs without the gate and stops at the first `check` after any
    /// publication began. Its result counts only when none did: graph and SQL then belong to one
    /// published commit, just as under the gate. Otherwise the read is repeated once under it.
    pub(crate) fn whole_project_read<R>(
        &self,
        check_active: ActiveCheck<'_>,
        read: impl Fn(&IndexedGraph, ActiveCheck<'_>) -> Result<R>,
    ) -> Result<R> {
        let database = self.snapshot()?;
        let revision = self.revision.load(Ordering::Acquire);
        if revision.is_multiple_of(2) {
            self.require_coherent_publication()?;
            let check_unchanged = || {
                check_active()?;
                if self.revision.load(Ordering::Acquire) != revision {
                    return Err(DbError::invalid_value(
                        "a publication during an ungated read",
                        "an unchanged graph",
                    ));
                }
                Ok(())
            };
            let value = read(database.as_ref(), &check_unchanged);
            if self.revision.load(Ordering::Acquire) == revision {
                return value;
            }
        }
        check_active()?;
        self.stable_read(|graph| read(graph, check_active))
    }

    fn require_coherent_publication(&self) -> Result<()> {
        let publication_failure = self
            .semantic_publication_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(message) = publication_failure {
            return Err(DbError::Grafeo(format!(
                "semantic graph publication failed: {message}"
            )));
        }
        Ok(())
    }

    pub(crate) fn cached_projection(
        &self,
        commit_version: i64,
        request: &SemanticGraphProjectionRequest,
    ) -> Option<SemanticGraphProjection> {
        let mut cache = self
            .projection_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self
            .semantic_publication_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
        {
            return None;
        }
        let position = cache.iter().position(|entry| {
            entry.commit_version == commit_version && entry.request == *request
        })?;
        let entry = cache.remove(position)?;
        let projection = entry.projection.clone();
        cache.push_back(entry);
        Some(projection)
    }

    pub(crate) fn cache_projection(
        &self,
        commit_version: i64,
        request: SemanticGraphProjectionRequest,
        projection: SemanticGraphProjection,
    ) {
        let mut cache = self
            .projection_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self
            .semantic_publication_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
        {
            return;
        }
        if let Some(position) = cache
            .iter()
            .position(|entry| entry.commit_version == commit_version && entry.request == request)
        {
            cache.remove(position);
        }
        if cache.len() == PROJECTION_CACHE_CAPACITY {
            cache.pop_front();
        }
        cache.push_back(CachedProjection {
            commit_version,
            request,
            projection,
        });
    }

    /// Runs a graph-dependent planner while others may write. If one of them did, it runs again
    /// while they wait: otherwise small writes could outdate the plan of a large one forever.
    pub(crate) fn plan<T>(
        &self,
        plan: impl Fn(&IndexedGraph) -> Result<T>,
    ) -> Result<VersionedGraphPlan<'_, T>> {
        let database = self.snapshot()?;
        let revision = self.settled_revision().or_else(|_| {
            // A publication is under way; it holds this gate until it is done.
            let _done = self.graph_gate.read().unwrap_or_else(|p| p.into_inner());
            self.settled_revision()
        })?;
        let value = plan(database.as_ref());
        if self.revision.load(Ordering::Acquire) != revision {
            return self.plan_reserved(plan);
        }
        value.map(|value| VersionedGraphPlan {
            revision,
            value,
            reserved: None,
        })
    }

    /// Runs a planner while no one else can write, so nothing outdates its plan before it is
    /// published. The planner must not write itself: it would wait for its own reservation.
    pub(crate) fn plan_reserved<T>(
        &self,
        plan: impl Fn(&IndexedGraph) -> Result<T>,
    ) -> Result<VersionedGraphPlan<'_, T>> {
        let graph = self.snapshot()?;
        let admission = lock_ignoring_poison(&self.write_admission);
        Ok(VersionedGraphPlan {
            revision: self.settled_revision()?,
            value: plan(graph.as_ref())?,
            reserved: Some(WriterReservation {
                admission,
                _graph: graph,
            }),
        })
    }

    /// The revision unless a publication is under way. One that panicked never ends: without
    /// this error, later writes would wait for it forever.
    fn settled_revision(&self) -> Result<u64> {
        let revision = self.revision.load(Ordering::Acquire);
        if revision.is_multiple_of(2) {
            return Ok(revision);
        }
        Err(DbError::Grafeo(
            "an earlier graph write stopped midway".to_string(),
        ))
    }

    /// Checkpoints a published graph while allowing stable readers to proceed.
    pub(crate) fn checkpoint(&self) -> Result<()> {
        // Held, so the loaded data is not released meanwhile.
        let _graph = self.snapshot()?;
        self.join_automatic_checkpoint();
        self.checkpoint_published_graph(false)
    }

    fn checkpoint_published_graph(&self, automatic: bool) -> Result<()> {
        let started = Instant::now();
        // Writers wait here, not on the RwLock: a queued writer must not block new readers.
        let _admission = self
            .write_admission
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _snapshot = self.graph_gate.read().unwrap_or_else(|p| p.into_inner());
        self.require_coherent_publication()?;
        if automatic && !self.checkpoint_due() {
            return Ok(());
        }
        #[cfg(test)]
        self.work
            .checkpoints_started
            .fetch_add(1, Ordering::Relaxed);
        tracing::info!(
            event = "grafeo_checkpoint_started",
            automatic,
            admission_wait_ms = started.elapsed().as_millis() as u64,
            changed_entities = self.committed_semantic_entities.load(Ordering::Acquire)
        );
        #[cfg(test)]
        if let Some(probe) = self.work.checkpoint_probe.lock().unwrap().take() {
            probe.entered.send(()).unwrap();
            probe.release.recv().unwrap();
        }
        let graph = self.opened();
        // Grafeo checks the space only after it gave up its record of changed blocks: refused
        // there, the next checkpoint writes the whole graph again. Checked first, it keeps it.
        let checked = match graph.file_manager() {
            Some(file) => file.check_checkpoint_space(),
            None => Ok(()),
        };
        let result = checked
            .and_then(|()| graph.wal_checkpoint())
            .map_err(|error| match error {
                // Startup must distinguish storage exhaustion from corruption after replay.
                grafeo::Error::Io(error) => DbError::Io(error),
                grafeo::Error::Storage(error)
                    if matches!(*error, grafeo_common::utils::error::StorageError::Full) =>
                {
                    DbError::Io(std::io::ErrorKind::StorageFull.into())
                }
                error => DbError::Grafeo(format!("wal_checkpoint failed: {error}")),
            });
        tracing::info!(
            event = "grafeo_checkpoint_finished",
            automatic,
            elapsed_ms = started.elapsed().as_millis() as u64,
            success = result.is_ok()
        );
        result?;
        self.committed_semantic_entities.store(0, Ordering::Release);
        // GRAFEO06-REVIEW(28): post-checkpoint entity count reads the committed view; 0.5 counted the live store.
        let counted = self.opened().committed_snapshot()?;
        let view = counted.view();
        self.graph_entities.store(
            counted.node_count(view).db()? + counted.edge_count(view).db()?,
            Ordering::Release,
        );
        *self
            .last_checkpoint_error
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = None;
        Ok(())
    }

    fn checkpoint_due(&self) -> bool {
        self.committed_semantic_entities.load(Ordering::Acquire)
            >= checkpoint_threshold(self.graph_entities.load(Ordering::Acquire))
    }

    fn schedule_automatic_checkpoint(&self) {
        self.schedule_maintenance(Self::run_automatic_checkpoints);
    }

    /// Starts `run` on the background thread unless it is already busy; it
    /// re-checks the checkpoint counter when it finishes.
    fn schedule_maintenance(&self, run: fn(&Self)) {
        let mut worker = self
            .automatic_checkpoint
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if worker.running {
            return;
        }
        let Some(state) = self.weak_self.upgrade() else {
            return;
        };
        // The previous thread cleared `running` and is exiting.
        if let Some(finished) = worker.handle.take() {
            let _ = finished.join();
        }
        match std::thread::Builder::new()
            .name("grafeo-checkpoint".into())
            .spawn(move || run(&state))
        {
            Ok(handle) => {
                worker.running = true;
                worker.handle = Some(handle);
            }
            Err(error) => tracing::error!(
                error = %error,
                "automatic semantic graph checkpoint thread failed to start"
            ),
        }
    }

    fn run_release(&self) {
        self.release_loaded_data(RELEASE_ABOVE_BYTES);
        self.run_automatic_checkpoints();
    }

    fn run_automatic_checkpoints(&self) {
        loop {
            let succeeded = self.automatic_checkpoint();
            let mut worker = self
                .automatic_checkpoint
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            // A failed checkpoint waits for the next due commit instead of spinning.
            if !(succeeded && self.checkpoint_due()) {
                worker.running = false;
                return;
            }
        }
    }

    /// Waits for an in-flight automatic checkpoint so explicit checkpoints and
    /// close never race it.
    pub(crate) fn join_automatic_checkpoint(&self) {
        let handle = self
            .automatic_checkpoint
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .handle
            .take();
        if handle.is_some_and(|handle| handle.join().is_err()) {
            self.automatic_checkpoint
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .running = false;
        }
    }

    fn record_semantic_publication_while_writer_gate_held(&self, changed_entities: usize) -> bool {
        if changed_entities == 0 {
            return false;
        }
        self.invalidate_graph_read_caches();
        let previous = self.committed_semantic_entities.load(Ordering::Acquire);
        let current = previous.saturating_add(changed_entities);
        self.committed_semantic_entities
            .store(current, Ordering::Release);
        current >= checkpoint_threshold(self.graph_entities.load(Ordering::Acquire))
    }

    fn automatic_checkpoint(&self) -> bool {
        // Held, so the loaded data is not released meanwhile.
        let Some(_graph) = self.current() else {
            return false;
        };
        match self.checkpoint_published_graph(true) {
            Ok(()) => true,
            Err(error) => {
                let message = error.to_string();
                *self
                    .last_checkpoint_error
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(message.clone());
                metrics::counter!(
                    "lumvise_db_wal_checkpoint_failures_total",
                    "reason" => "automatic"
                )
                .increment(1);
                tracing::error!(
                    changed_entities = self.committed_semantic_entities.load(Ordering::Acquire),
                    error = %message,
                    "automatic semantic graph checkpoint failed after durable publication"
                );
                false
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn write<R>(
        &self,
        write: impl FnOnce(&GraphTransaction<'_>) -> Result<R>,
    ) -> Result<R> {
        match self.write_inner(None, write)? {
            ConditionalGraphWrite::Applied(value) => Ok(value),
            ConditionalGraphWrite::Stale => {
                unreachable!("unconditional graph write cannot be stale")
            }
        }
    }

    /// Applies a plan only when no writer has changed the graph since its
    /// planner observed it. A stale plan never begins a Grafeo transaction.
    #[cfg(test)]
    pub(crate) fn write_if_revision<R>(
        &self,
        expected_revision: u64,
        write: impl FnOnce(&GraphTransaction<'_>) -> Result<R>,
    ) -> Result<ConditionalGraphWrite<R>> {
        self.write_inner(Some(expected_revision), write)
    }

    /// Runs the same publication path without a plan revision check.
    #[cfg(test)]
    pub(crate) fn write_semantic_through_post_commit<R, T>(
        &self,
        write: impl FnOnce(&GraphTransaction<'_>) -> Result<R>,
        after_commit: impl FnOnce(R) -> Result<T>,
        mutation_count: impl FnOnce(&T) -> usize,
    ) -> Result<GraphPostCommit<T>> {
        match self.publish_exclusively(None, |publication| {
            publication.commit(None, write, after_commit, mutation_count)
        })? {
            ConditionalGraphWrite::Applied(result) => Ok(result),
            ConditionalGraphWrite::Stale => {
                unreachable!("unconditional graph write cannot be stale")
            }
        }
    }

    #[cfg(test)]
    fn write_inner<R>(
        &self,
        expected_revision: Option<u64>,
        write: impl FnOnce(&GraphTransaction<'_>) -> Result<R>,
    ) -> Result<ConditionalGraphWrite<R>> {
        let graph = self.snapshot()?;
        let wait_started = Instant::now();
        let _admission = self
            .write_admission
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let _writer = self
            .graph_gate
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        metrics::histogram!("lumvise_db_writer_gate_wait_seconds", "gate" => "graph")
            .record(wait_started.elapsed().as_secs_f64());
        let revision = self.revision.load(Ordering::Acquire);
        if expected_revision.is_some_and(|expected| expected != revision)
            || !revision.is_multiple_of(2)
        {
            return Ok(ConditionalGraphWrite::Stale);
        }
        self.revision.fetch_add(1, Ordering::AcqRel);
        let transaction = match GraphTransaction::begin(graph.as_ref(), &self.work) {
            Ok(transaction) => transaction,
            Err(error) => {
                self.revision.fetch_add(1, Ordering::Release);
                return Err(error);
            }
        };
        let write_result = write(&transaction);
        if transaction.elements_changed.get() {
            self.element_revision.fetch_add(1, Ordering::Release);
        }
        let result = self.finish_indexed(transaction, write_result);
        self.revision.fetch_add(1, Ordering::Release);
        result.into_result().map(ConditionalGraphWrite::Applied)
    }

    fn invalidate_projection_cache_after_publication_failure(&self, error: &DbError) {
        self.invalidate_graph_read_caches();
        *self
            .semantic_publication_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(error.to_string());
    }

    fn invalidate_graph_read_caches(&self) {
        self.projection_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        *self
            .project_roots_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }

    #[cfg(test)]
    pub(crate) fn reset_gate_work(&self) {
        self.work
            .gate_find_nodes_by_property
            .store(0, Ordering::Relaxed);
        self.work.stable_read_attempts.store(0, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn gate_work(&self) -> GraphGateWork {
        GraphGateWork {
            find_nodes_by_property: self
                .work
                .gate_find_nodes_by_property
                .load(Ordering::Relaxed),
            stable_read_attempts: self.work.stable_read_attempts.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    pub(crate) fn committed_semantic_entities(&self) -> usize {
        self.committed_semantic_entities.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(crate) fn projection_cache_len(&self) -> usize {
        self.projection_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

impl<'graph> GraphTransaction<'graph> {
    fn begin(database: &'graph IndexedGraph, _work: &'graph GraphWork) -> Result<Self> {
        let mut session = database.session();
        session
            .begin_transaction()
            .map_err(|error| DbError::Grafeo(error.to_string()))?;
        Ok(Self {
            _database: database,
            session,
            semantic_node_ids: RefCell::new(BTreeMap::new()),
            semantic_labels: RefCell::new(HashMap::new()),
            elements_changed: Cell::new(false),
            path_mutations: RefCell::new(HashSet::new()),
            path_deletions: RefCell::new(HashSet::new()),
            #[cfg(test)]
            work: _work,
        })
    }

    fn finish<R>(mut self, result: Result<R>) -> GraphTransactionCompletion<R> {
        match result {
            Ok(value) => match self.session.commit() {
                Ok(()) => GraphTransactionCompletion::Committed(value),
                Err(
                    error @ grafeo::Error::Transaction(
                        TransactionError::LogWriteFailed(_) | TransactionError::LogUnavailable(_),
                    ),
                ) => GraphTransactionCompletion::RolledBack(DbError::Grafeo(error.to_string())),
                Err(error) => {
                    GraphTransactionCompletion::Uncertain(DbError::Grafeo(error.to_string()))
                }
            },
            Err(error) => match self.session.rollback() {
                Ok(()) => GraphTransactionCompletion::RolledBack(error),
                Err(rollback) => GraphTransactionCompletion::Uncertain(DbError::Grafeo(format!(
                    "write failed with {error}; rollback also failed with {rollback}"
                ))),
            },
        }
    }

    pub(crate) fn create_node_with_props<'a>(
        &self,
        labels: &[&str],
        properties: impl IntoIterator<Item = (&'a str, GrafeoValue)>,
    ) -> Result<NodeId> {
        let node = self
            .session
            .create_node_with_props(labels, properties)
            .map_err(|error| DbError::Grafeo(error.to_string()))?;
        let semantic = labels.contains(&"SemanticElement");
        self.semantic_labels.borrow_mut().insert(node, semantic);
        self.path_mutations.borrow_mut().insert(node.0);
        if semantic {
            self.elements_changed.set(true);
        }
        Ok(node)
    }

    pub(crate) fn create_semantic_node<'a>(
        &self,
        semantic_element_id: &str,
        properties: impl IntoIterator<Item = (&'a str, GrafeoValue)>,
    ) -> Result<NodeId> {
        let node_id = self.create_node_with_props(&["SemanticElement"], properties)?;
        self.semantic_node_ids
            .borrow_mut()
            .insert(semantic_element_id.to_string(), node_id);
        Ok(node_id)
    }

    fn note_element_mutation(&self, node_id: NodeId) -> Result<()> {
        self.path_mutations.borrow_mut().insert(node_id.0);
        let known = self.semantic_labels.borrow().get(&node_id).copied();
        let semantic = match known {
            Some(semantic) => semantic,
            None => {
                // GRAFEO06-REVIEW(29): inside the write transaction; session reads include its own uncommitted writes.
                let semantic = self
                    .session
                    .get_node(node_id)
                    .db()?
                    .is_some_and(|node| node.has_label("SemanticElement"));
                self.semantic_labels.borrow_mut().insert(node_id, semantic);
                semantic
            }
        };
        if semantic {
            self.elements_changed.set(true);
        }
        Ok(())
    }

    pub(crate) fn create_edge_with_props<'a>(
        &self,
        source: NodeId,
        target: NodeId,
        edge_type: &str,
        properties: impl IntoIterator<Item = (&'a str, GrafeoValue)>,
    ) -> Result<EdgeId> {
        self.session
            .create_edge_with_props(source, target, edge_type, properties)
            .map_err(|error| DbError::Grafeo(error.to_string()))
    }

    pub(crate) fn delete_node(&self, node_id: NodeId) -> Result<bool> {
        self.note_element_mutation(node_id)?;
        if self.path_mutations.borrow().contains(&node_id.0) {
            self.path_deletions.borrow_mut().insert(node_id.0);
        }
        // GRAFEO06-DELETE(1): 0.5 deleted the node and left its edges dangling; 0.6 `delete_node`
        // refuses a node with edges, so detach to keep every existing deletion succeeding.
        self.session.detach_delete_node(node_id).db()
    }

    pub(crate) fn delete_edge(&self, edge_id: EdgeId) -> Result<bool> {
        self.session.delete_edge(edge_id).db()
    }

    #[cfg(test)]
    pub(crate) fn find_nodes_by_property(
        &self,
        property: &str,
        value: &GrafeoValue,
    ) -> Result<Vec<NodeId>> {
        self.work
            .gate_find_nodes_by_property
            .fetch_add(1, Ordering::Relaxed);
        // GRAFEO06-REVIEW(32): test-only; reads the committed index, not the transaction's own nodes.
        self._database.find_nodes_by_property(property, value).db()
    }

    pub(crate) fn get_node(
        &self,
        node_id: NodeId,
    ) -> Result<Option<grafeo_core::graph::lpg::Node>> {
        // GRAFEO06-REVIEW(30): inside the write transaction; session reads include its own uncommitted writes.
        self.session.get_node(node_id).db()
    }

    pub(crate) fn get_edge(
        &self,
        edge_id: EdgeId,
    ) -> Result<Option<grafeo_core::graph::lpg::Edge>> {
        // GRAFEO06-REVIEW(31): inside the write transaction; session reads include its own uncommitted writes.
        self.session.get_edge(edge_id).db()
    }

    pub(crate) fn set_node_property(
        &self,
        node_id: NodeId,
        property: &str,
        value: GrafeoValue,
    ) -> Result<()> {
        self.note_element_mutation(node_id)?;
        self.session
            .set_node_property(node_id, property, value)
            .map_err(|error| DbError::Grafeo(error.to_string()))
    }

    /// Records the commit in the graph itself, as proof for a start after an interruption.
    pub(crate) fn mark_publication(&self, commit_version: i64) -> Result<()> {
        let commit = (MARKED_COMMIT, GrafeoValue::from(commit_version));
        match publication_marker(self._database)? {
            Some((node, _)) => self.set_node_property(node, commit.0, commit.1),
            None => self
                .create_node_with_props(&[PUBLICATION_MARKER], [commit])
                .map(drop),
        }
    }

    pub(crate) fn set_edge_property(
        &self,
        edge_id: EdgeId,
        property: &str,
        value: GrafeoValue,
    ) -> Result<()> {
        self.session
            .set_edge_property(edge_id, property, value)
            .map_err(|error| DbError::Grafeo(error.to_string()))
    }

    #[cfg(test)]
    pub(crate) fn iter_edges(&self) -> Vec<grafeo_core::graph::lpg::Edge> {
        // GRAFEO06-REVIEW(33): test-only; committed edges, not the transaction's own.
        self._database.all_edges().unwrap()
    }

    #[cfg(test)]
    pub(crate) fn semantic_node_ids(&self) -> BTreeMap<String, NodeId> {
        self.semantic_node_ids.borrow().clone()
    }

    pub(crate) fn semantic_node_id(&self, semantic_element_id: &str) -> Option<NodeId> {
        self.semantic_node_ids
            .borrow()
            .get(semantic_element_id)
            .copied()
    }
}

mod path_reads;
mod project_roots;
mod publication;

#[cfg(test)]
mod tests;

fn lock_ignoring_poison<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
