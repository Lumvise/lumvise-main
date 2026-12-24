//! Owns private LocalPersistence startup and runtime coordination. Call through
//! DbCore::open/in_memory; disk admission and checkpoint deferral remain internal.

use crate::SemanticRecoveryStatus;
use crate::local::clock::{Clock, SystemClock};
use crate::local::grafeo::change_hooks::{ChangeBuffer, ChangeHooks};
use crate::local::grafeo::compaction::{
    GRAPH_COPY_MARGIN_BYTES, StartupCheckpointEnvironment, SystemStartupCheckpointEnvironment,
    parent_directory,
};
use crate::local::grafeo::graph_rows::configure_semantic_indexes;
use crate::local::grafeo::graph_store::{GraphInitializer, GraphStore, publication_marker};
use crate::local::grafeo::indexed_graph::{IndexedGraph, ScannedEntries};
use crate::local::grafeo::storage_manager::StorageManager;
use crate::local::sql::artifact_blobs::ArtifactBlobRepository;
use crate::local::sql::commits::{
    interrupted_publication, latest_published_commit_version, published_commit_timestamp,
    reject_unresolved_commit, resolve_interrupted_history_deletions, semantic_recovery_status,
    settle_interrupted_publication,
};
use crate::local::sql::connections::SqlConnections;
#[cfg(test)]
use crate::local::sql::plugin_data::PluginDataRepository;
#[cfg(test)]
use crate::local::sql::plugin_deliveries::PluginDeliveryRepository;
#[cfg(test)]
use crate::local::sql::plugin_settings::PluginSettingsRepository;
#[cfg(test)]
use crate::local::sql::settings::PersistentSettingsRepository;
use crate::{DbError, Result};
use grafeo::GrafeoDB;
use lumvise_resource_routing::InvocationControl;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::Duration;

const STORAGE_CHANGE_BROADCAST_CAPACITY: usize = 1_024;

static IN_MEMORY_GRAPH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub struct DbCore {
    pub(crate) conn: Arc<SqlConnections>,
    pub(crate) graph: GraphStore,
    pub(crate) storage_change_generation: Arc<AtomicU64>,
    storage_change_signal: Arc<(Mutex<u64>, Condvar)>,
    storage_change_sender: Arc<tokio::sync::broadcast::Sender<u64>>,
    pub(crate) change_buffer: Arc<Mutex<ChangeBuffer>>,
    pub(crate) change_hook_operations: Mutex<()>,
    clock: Arc<dyn Clock>,
    // Declared after `graph` so the graph closes before its temporary files are removed.
    _temporary_graph: Option<TemporaryGraphFiles>,
}

/// Removes an in-memory database's temporary graph file, WAL and lock siblings on drop.
struct TemporaryGraphFiles(PathBuf);

impl Drop for TemporaryGraphFiles {
    fn drop(&mut self) {
        let (Some(directory), Some(name)) = (self.0.parent(), self.0.file_name()) else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(directory) else {
            return;
        };
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with(&*name.to_string_lossy())
            {
                let path = entry.path();
                let _ = if path.is_dir() {
                    std::fs::remove_dir_all(&path)
                } else {
                    std::fs::remove_file(&path)
                };
            }
        }
    }
}

impl DbCore {
    /// Opens a DB Core database file and initializes the schema.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, SemanticPersistence, RelationalPersistence};
    ///
    /// let directory = tempfile::tempdir().unwrap();
    /// let persistence = LocalPersistence::open(directory.path().join("db.sqlite")).unwrap();
    /// assert!(SemanticPersistence::readiness(&persistence).unwrap().ready);
    /// assert!(RelationalPersistence::readiness(&persistence).unwrap().ready);
    /// ```
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_clock(path, Arc::new(SystemClock))
    }

    /// Opens DB Core with an injected clock for deterministic lease behavior.
    pub fn open_with_clock(path: impl AsRef<Path>, clock: Arc<dyn Clock>) -> Result<Self> {
        Self::open_composed(path, clock, Arc::new(SystemStartupCheckpointEnvironment))
    }

    fn open_composed<E>(
        path: impl AsRef<Path>,
        clock: Arc<dyn Clock>,
        checkpoint_environment: Arc<E>,
    ) -> Result<Self>
    where
        E: StartupCheckpointEnvironment + Send + Sync + 'static,
    {
        let path = path.as_ref().to_path_buf();
        let graph_path = graph_path_for_database(&path);
        create_database_parent(&path)?;
        let conn = Arc::new(timed_startup_phase("sqlite_open", || {
            SqlConnections::open(&path, graph_path.try_exists()?)
        })?);
        resolve_interrupted_history_deletions(&conn.write_conn())?;
        let graph = finish_interrupted_publication(&conn, &graph_path, &*checkpoint_environment)?;
        reject_unresolved_commit(&conn.read_conn())?;
        Self::compose(conn, graph_path, clock, checkpoint_environment, graph, None)
    }

    /// Wires SQL to a lazily opened graph. The graph file is not touched here: the
    /// published watermark comes from SQL and every graph startup step runs on the
    /// first graph access (see `GraphInitializer`).
    fn compose<E>(
        conn: Arc<SqlConnections>,
        graph_path: PathBuf,
        clock: Arc<dyn Clock>,
        checkpoint_environment: Arc<E>,
        opened_graph: Option<IndexedGraph>,
        temporary_graph: Option<TemporaryGraphFiles>,
    ) -> Result<Self>
    where
        E: StartupCheckpointEnvironment + Send + Sync + 'static,
    {
        let storage_change_generation = Arc::new(AtomicU64::new(0));
        let storage_change_signal = Arc::new((Mutex::new(0), Condvar::new()));
        let storage_change_sender =
            Arc::new(tokio::sync::broadcast::channel(STORAGE_CHANGE_BROADCAST_CAPACITY).0);
        let latest_published_revision = {
            let conn = conn.read_conn();
            let version = latest_published_commit_version(&conn)?;
            (version, published_commit_timestamp(&conn, version)?)
        };
        let change_buffer = Arc::new(Mutex::new(ChangeBuffer::new(latest_published_revision.0)));
        let graph = GraphStore::lazy(GraphInitializer {
            open: Box::new({
                let graph_path = graph_path.clone();
                let environment = Arc::clone(&checkpoint_environment);
                let opened = Mutex::new(opened_graph);
                move || {
                    let opened = opened
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .take();
                    opened.map_or_else(
                        || open_graph_database(&graph_path, environment.as_ref()),
                        Ok,
                    )
                }
            }),
            after_open: Box::new({
                let conn = Arc::clone(&conn);
                let generation = Arc::clone(&storage_change_generation);
                let signal = Arc::clone(&storage_change_signal);
                let sender = Arc::clone(&storage_change_sender);
                let change_buffer = Arc::clone(&change_buffer);
                let clock = Arc::clone(&clock);
                move |graph| {
                    timed_startup_phase("graph_checkpoint", || {
                        checkpoint_graph_on_startup(graph, checkpoint_environment.as_ref())
                    })?;
                    StorageManager::new(
                        &conn,
                        graph,
                        &generation,
                        &signal,
                        &sender,
                        &change_buffer,
                        &clock,
                    )
                    .semantic_storage()
                    .expire_text_vector_generations()
                }
            }),
            reopen: Box::new({
                let graph_path = graph_path.clone();
                move |entries| reopen_graph_database(&graph_path, entries)
            }),
        });
        graph.remember_published_commit(latest_published_revision.0, latest_published_revision.1);
        Ok(Self {
            conn,
            graph,
            storage_change_generation,
            storage_change_signal,
            storage_change_sender,
            clock,
            change_buffer,
            change_hook_operations: Mutex::new(()),
            _temporary_graph: temporary_graph,
        })
    }

    /// Opens an in-memory DB Core database for deterministic tests.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, SemanticPersistence, RelationalPersistence};
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// assert!(SemanticPersistence::readiness(&persistence).unwrap().ready);
    /// assert!(RelationalPersistence::readiness(&persistence).unwrap().ready);
    /// ```
    pub fn in_memory() -> Result<Self> {
        Self::in_memory_with_clock(Arc::new(SystemClock))
    }

    /// Opens an in-memory database with an injected clock.
    pub fn in_memory_with_clock(clock: Arc<dyn Clock>) -> Result<Self> {
        let conn = Arc::new(SqlConnections::in_memory()?);
        let graph_path = in_memory_graph_path();
        let temporary_graph = TemporaryGraphFiles(graph_path.clone());
        Self::compose(
            conn,
            graph_path,
            clock,
            Arc::new(SystemStartupCheckpointEnvironment),
            None,
            Some(temporary_graph),
        )
    }

    #[cfg(all(test, debug_assertions))]
    /// Holds the SQL writer connection while a test exercises concurrent readers.
    ///
    /// # Example
    ///
    /// ```ignore
    /// db.hold_sql_writer_for_test(|| {});
    /// ```
    pub fn hold_sql_writer_for_test<R>(&self, hold: impl FnOnce() -> R) -> R {
        let _conn = self.conn.write_conn();
        hold()
    }

    /// Returns the SQL persistent settings repository.
    ///
    /// # Example
    ///
    /// ```
    /// let db = lumvise_db_core::DbCore::in_memory().unwrap();
    /// db.persistent_settings().set_json("app", "theme", &serde_json::json!("dark")).unwrap();
    /// ```
    #[cfg(test)]
    pub fn persistent_settings(&self) -> PersistentSettingsRepository<'_> {
        PersistentSettingsRepository::new(&self.conn)
    }

    /// Returns the SQL plugin settings repository.
    ///
    /// # Example
    ///
    /// ```
    /// let db = lumvise_db_core::DbCore::in_memory().unwrap();
    /// db.plugin_settings().set_config("assistant", true, &serde_json::json!({})).unwrap();
    /// ```
    #[cfg(test)]
    pub fn plugin_settings(&self) -> PluginSettingsRepository<'_> {
        PluginSettingsRepository::new(&self.conn)
    }

    /// Returns the SQL plugin-owned data repository.
    ///
    /// # Example
    ///
    /// ```
    /// let db = lumvise_db_core::DbCore::in_memory().unwrap();
    /// db.plugin_data().ensure_table("builtin.assistant", "cache", &serde_json::json!({})).unwrap();
    /// ```
    #[cfg(test)]
    pub fn plugin_data(&self) -> PluginDataRepository<'_> {
        PluginDataRepository::new(&self.conn)
    }

    /// Returns durable compiled-plugin background registration and delivery state.
    ///
    /// # Example
    /// ```
    /// let db = lumvise_db_core::DbCore::in_memory().unwrap();
    /// assert!(db.plugin_deliveries().active_registrations().unwrap().is_empty());
    /// ```
    #[cfg(test)]
    pub fn plugin_deliveries(&self) -> PluginDeliveryRepository<'_> {
        PluginDeliveryRepository::new(&self.conn)
    }

    /// Returns the SQL artifact blob repository.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, SemanticOperation, SemanticPersistence, SemanticResult};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let result = SemanticPersistence::execute(
    ///     &persistence,
    ///     SemanticOperation::ArtifactBlobPut {
    ///         content_ref: "blob://a".into(),
    ///         artifact_id: "a".into(),
    ///         media_type: "text/plain".into(),
    ///         content: b"x".to_vec(),
    ///     },
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(result, SemanticResult::ArtifactBlob(Some(blob)) if blob.content.as_slice() == b"x"));
    /// ```
    pub fn artifact_blobs(&self) -> ArtifactBlobRepository<'_> {
        ArtifactBlobRepository::with_clock(&self.conn, Arc::clone(&self.clock))
    }

    /// Returns the Grafeo storage manager boundary.
    pub fn storage_manager(&self) -> StorageManager<'_> {
        StorageManager::new(
            &self.conn,
            &self.graph,
            &self.storage_change_generation,
            &self.storage_change_signal,
            &self.storage_change_sender,
            &self.change_buffer,
            &self.clock,
        )
    }
    /// Creates a deterministic graph-only PZ v1 snapshot at `output_path`.
    #[cfg(test)]
    pub fn create_semantic_snapshot(
        &self,
        project_root: impl AsRef<str>,
        output_path: impl AsRef<Path>,
    ) -> Result<crate::PzSnapshotResult> {
        self.create_semantic_snapshot_controlled(
            project_root,
            output_path,
            &InvocationControl::sixty_seconds(),
        )
    }

    /// Creates a PZ snapshot while observing an App/Plugin invocation control.
    pub fn create_semantic_snapshot_controlled(
        &self,
        project_root: impl AsRef<str>,
        output_path: impl AsRef<Path>,
        control: &InvocationControl,
    ) -> Result<crate::PzSnapshotResult> {
        crate::local::pz::create_semantic_snapshot_controlled(
            &self.storage_manager(),
            project_root.as_ref(),
            output_path,
            control,
        )
    }

    /// Imports a PZ snapshot while observing an App/Plugin invocation control.
    pub fn import_semantic_snapshot_controlled(
        &self,
        project_root: impl AsRef<str>,
        input_path: impl AsRef<Path>,
        control: &InvocationControl,
    ) -> Result<crate::PzImportResult> {
        crate::local::pz::import_semantic_snapshot_controlled(
            &self.storage_manager(),
            project_root.as_ref(),
            input_path,
            control,
        )
    }

    /// Returns the durable, level-triggered semantic graph change-hook module.
    pub fn change_hooks(&self) -> ChangeHooks<'_> {
        ChangeHooks::new(self)
    }

    /// Returns the in-process generation advanced after each published graph commit.
    #[cfg(test)]
    pub fn storage_change_generation(&self) -> u64 {
        self.storage_change_generation.load(Ordering::Acquire)
    }

    /// Waits until a published semantic revision exceeds `after_revision`.
    ///
    /// The signal mutex is held while sampling the published head, so a commit
    /// cannot land between that observation and the condition-variable wait.
    pub fn wait_for_semantic_revision(
        &self,
        after_revision: i64,
        timeout: Option<Duration>,
    ) -> Result<i64> {
        if after_revision < 0 {
            return Err(DbError::invalid_value(
                after_revision.to_string(),
                "non-negative revision",
            ));
        }
        let (generation, changed) = self.storage_change_signal.as_ref();
        let seen = generation
            .lock()
            .map_err(|_| DbError::Grafeo("storage change signal poisoned".to_string()))?;
        let head = self.latest_published_commit_version()?;
        if head > after_revision {
            return Ok(head);
        }
        let seen = match timeout {
            Some(timeout) => {
                changed
                    .wait_timeout(seen, timeout)
                    .map_err(|_| {
                        DbError::Grafeo("storage change signal wait poisoned".to_string())
                    })?
                    .0
            }
            None => changed
                .wait(seen)
                .map_err(|_| DbError::Grafeo("storage change signal wait poisoned".to_string()))?,
        };
        drop(seen);
        self.latest_published_commit_version()
    }

    /// Returns the latest published coherent semantic commit version.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, SemanticOperation, SemanticPersistence, SemanticResult};
    /// use lumvise_resource_routing::InvocationControl;
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// let control = InvocationControl::sixty_seconds();
    /// let result = SemanticPersistence::execute(
    ///     &persistence,
    ///     SemanticOperation::SemanticRevision,
    ///     &control,
    /// ).unwrap();
    /// assert!(matches!(result, SemanticResult::SemanticRevision { commit_version: 0 }));
    /// ```
    pub fn latest_published_commit_version(&self) -> Result<i64> {
        let conn = self.conn.read_conn();
        latest_published_commit_version(&conn)
    }

    pub(crate) fn structure_revision(&self, project_root: &str) -> i64 {
        self.change_buffer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .structure_revision(project_root)
    }

    /// Reports unresolved semantic commits that require recovery before writes.
    ///
    /// Callers observe semantic readiness through `SemanticPersistence`; detailed
    /// recovery state remains internal.
    ///
    /// # Example
    ///
    /// ```
    /// use lumvise_db_core::{LocalPersistence, SemanticPersistence};
    ///
    /// let persistence = LocalPersistence::in_memory().unwrap();
    /// assert!(SemanticPersistence::readiness(&persistence).unwrap().ready);
    /// ```
    pub fn semantic_recovery_status(&self) -> Result<Option<SemanticRecoveryStatus>> {
        let conn = self.conn.read_conn();
        semantic_recovery_status(&conn)
    }

    /// Checkpoints committed graph state into the graph file; does not pack the file.
    /// Safe to call concurrently with reads; blocks active writers briefly.
    ///
    /// # Example
    ///
    /// ```ignore
    /// db.maintenance()?;
    /// ```
    pub fn maintenance(&self) -> Result<()> {
        self.graph.checkpoint()
    }
}

fn create_database_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn graph_path_for_database(database_path: &Path) -> PathBuf {
    let mut graph_path = database_path.to_path_buf();
    let file_name = database_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("lumvise.db");
    graph_path.set_file_name(format!("{file_name}.semantic.grafeo"));
    graph_path
}

fn in_memory_graph_path() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let sequence = IN_MEMORY_GRAPH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "lumvise-db-core-{}-{nanos}-{sequence}.semantic.grafeo",
        std::process::id()
    ))
}

fn checkpoint_graph_on_startup(
    graph: &GraphStore,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<()> {
    if let Some(file) = graph.snapshot()?.file_manager()
        && !startup_checkpoint_fits_disk(file.path(), &file.sidecar_wal_path(), environment)?
    {
        return Ok(());
    }
    finish_startup_checkpoint(graph, environment.checkpoint(|| graph.checkpoint()))
}

fn startup_checkpoint_fits_disk(
    graph_path: &Path,
    wal_path: &Path,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<bool> {
    let wal_bytes = startup_wal_bytes(wal_path)?;
    let graph_bytes = std::fs::metadata(graph_path)?.len();
    let available_bytes = environment
        .available_bytes(parent_directory(graph_path))
        .unwrap_or_else(|error| {
            tracing::warn!(target: "db-core::startup", event = "graph_checkpoint_disk_probe_failed", %error);
            u64::MAX
        });
    let required_bytes = graph_bytes.saturating_add(GRAPH_COPY_MARGIN_BYTES);
    if available_bytes >= required_bytes {
        return Ok(true);
    }
    tracing::warn!(target: "db-core::startup", event = "graph_checkpoint_skipped",
        reason = "insufficient_disk", available_bytes, required_bytes, graph_bytes, wal_bytes);
    Ok(false)
}

fn startup_wal_bytes(path: &Path) -> Result<u64> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    if metadata.is_file() {
        return Ok(metadata.len());
    }
    if !metadata.is_dir() {
        return Err(DbError::invalid_value(
            path.display().to_string(),
            "WAL file or directory containing WAL segments",
        ));
    }
    std::fs::read_dir(path)?.try_fold(0u64, |bytes, entry| {
        Ok(bytes.saturating_add(startup_wal_bytes(&entry?.path())?))
    })
}

fn finish_startup_checkpoint(graph: &GraphStore, result: Result<()>) -> Result<()> {
    let Err(error) = result else { return Ok(()) };
    if !matches!(&error, DbError::Io(io) if io.kind() == std::io::ErrorKind::StorageFull) {
        return Err(error);
    }
    // Grafeo retires WAL segments only after the new image is durable (#417).
    verify_recovered_graph_readable(graph).map_err(|read_error| {
        DbError::Grafeo(format!(
            "startup checkpoint failed ({error}); expected readable recovered graph: {read_error}"
        ))
    })?;
    tracing::warn!(target: "db-core::startup", event = "graph_checkpoint_deferred_storage_full", error = %error);
    Ok(())
}

fn verify_recovered_graph_readable(graph: &GraphStore) -> Result<()> {
    let database = graph.snapshot()?;
    let snapshot = database
        .snapshot()
        .map_err(|error| DbError::Grafeo(error.to_string()))?;
    snapshot
        .node_count(snapshot.view())
        .and_then(|_| snapshot.edge_count(snapshot.view()))
        .map(drop)
        .map_err(|error| DbError::Grafeo(error.to_string()))
}

/// Settles a publication that a crash, power loss or full disk interrupted, and returns the graph
/// it opened for that. Without proof in the graph the commit stays unresolved and stops the start.
fn finish_interrupted_publication(
    conn: &SqlConnections,
    graph_path: &Path,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<Option<IndexedGraph>> {
    let Some(interrupted) = interrupted_publication(&conn.read_conn())? else {
        return Ok(None);
    };
    let commit_version = interrupted.commit_version;
    // Opening fails while another process still publishes, so its commit is never settled here.
    let graph = open_graph_database(graph_path, environment)?;
    // SQL must not record an outcome that a power loss could still take back from the graph.
    if let Some(file) = graph.file_manager() {
        flush_files(&file.sidecar_wal_path())?;
    }
    let marked = publication_marker(&graph)?.map_or(0, |(_, version)| version);
    if marked > commit_version {
        return Err(DbError::invalid_value(
            marked.to_string(),
            format!("a graph no newer than its interrupted commit {commit_version}"),
        ));
    }
    let in_graph = marked == commit_version;
    settle_interrupted_publication(&conn.write_conn(), &interrupted, in_graph)?;
    tracing::warn!(target: "db-core::startup", event = "interrupted_publication_settled",
        commit_version, in_graph);
    Ok(Some(graph))
}

/// Flushes a file, or every file below a directory, to the drive.
fn flush_files(path: &Path) -> Result<()> {
    if !path.try_exists()? {
        return Ok(());
    }
    if !path.is_dir() {
        // Windows flushes only through a writable handle.
        let file = std::fs::OpenOptions::new().write(true).open(path)?;
        return Ok(file.sync_all()?);
    }
    for entry in std::fs::read_dir(path)? {
        flush_files(&entry?.path())?;
    }
    #[cfg(unix)]
    std::fs::File::open(path)?.sync_all()?;
    Ok(())
}

fn open_graph_database(
    path: &Path,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<IndexedGraph> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let _startup_lock = super::grafeo::compaction::lock_graph_startup(path)?;
    let scanned = if path.try_exists()? {
        // A failed scan only costs memory: the first lookup then builds from the open graph.
        timed_startup_phase("lookup_index_scan", || ScannedEntries::read(path))
            .inspect_err(|error| tracing::warn!(target: "db-core::startup", event = "lookup_index_scan_failed", %error))
            .ok()
    } else {
        None
    };
    let graph = timed_startup_phase("graph_open_and_replay", || {
        GrafeoDB::with_config(graph_config(path))
            .map_err(|error| crate::DbError::Grafeo(error.to_string()))
    })?;
    let graph = timed_startup_phase("graph_compaction", || {
        super::grafeo::compaction::compact_graph_on_startup(graph, &graph_config(path), environment)
    })?;
    timed_startup_phase("semantic_indexes", || configure_semantic_indexes(&graph))?;
    Ok(IndexedGraph::with_scanned(graph, scanned))
}

/// Opens an already prepared file again, reusing its lookup entries.
fn reopen_graph_database(path: &Path, entries: ScannedEntries) -> Result<IndexedGraph> {
    let _startup_lock = super::grafeo::compaction::lock_graph_startup(path)?;
    let graph = GrafeoDB::with_config(graph_config(path))
        .map_err(|error| crate::DbError::Grafeo(error.to_string()))?;
    configure_semantic_indexes(&graph)?;
    Ok(IndexedGraph::with_scanned(graph, Some(entries)))
}

/// Every committed transaction is durable on return: the WAL fsyncs once per
/// commit record. Grafeo's default batch cadence (100 ms / 1000 records)
/// instead flushed dozens of times inside one bulk snapshot commit.
fn graph_config(path: &Path) -> grafeo::Config {
    // Full-project revision receipts can exceed Grafeo's default 16 MiB property cap.
    grafeo::Config::persistent(path)
        .with_wal_durability(grafeo::DurabilityMode::Sync)
        .without_max_property_size()
        .with_memory_fraction(GRAPH_MEMORY_FRACTION)
}

/// Grafeo store memory budget as a share of system RAM. Grafeo 0.6.4 never
/// unloads read data and refuses writes past the limit (`GRAFEO-S001`), so a
/// low limit breaks writes instead of bounding memory; lazy open keeps RSS to
/// what queries actually read.
const GRAPH_MEMORY_FRACTION: f64 = 0.75;

fn timed_startup_phase<T>(phase: &'static str, operation: impl FnOnce() -> Result<T>) -> Result<T> {
    let started = std::time::Instant::now();
    tracing::info!(target: "db-core::startup", event = "database_startup_phase_started", phase);
    let result = operation();
    tracing::info!(target: "db-core::startup", event = "database_startup_phase_finished", phase,
        elapsed_ms = started.elapsed().as_secs_f64() * 1000.0, success = result.is_ok());
    result
}

#[cfg(test)]
mod tests;
