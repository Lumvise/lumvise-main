//! Owns optional startup graph-file packing. Runtime calls `compact_graph_on_startup`
//! before sharing the graph; startup checkpointing also reuses the disk/path
//! probes. Measurements, staging and rollback remain internal.

use crate::{DbError, Result};
use grafeo::{Config, GrafeoDB};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

mod block_copy;

const STAGING_PREFIX: &str = ".lumvise-graph-compaction-";
const ORIGINAL_BACKUP: &str = "original.grafeo";
/// Present while a swap runs. A folder that keeps it was left by a killed start, not by a failed
/// rollback, so its original is no longer needed once the live graph has opened.
const SWAP_IN_PROGRESS: &str = "swap-in-progress";
const GRAPH_FREE_PERCENT_THRESHOLD: u64 = 30;
pub(in crate::local) const GRAPH_COPY_MARGIN_BYTES: u64 = 256 * 1024 * 1024;

/// Startup admission, released even if a spawned probe inherited its descriptor.
pub(in crate::local) struct GraphStartupLock(File);

impl Drop for GraphStartupLock {
    fn drop(&mut self) {
        // Closing only this descriptor can leave a forked child's copy holding the lock.
        if let Err(error) = self.0.unlock() {
            tracing::warn!(target: "db-core::startup", event = "graph_startup_unlock_failed", %error);
        }
    }
}

/// Serializes graph opens across the close/rename/reopen gap. Runtime retains
/// the returned guard until startup finishes, e.g. `let _guard = lock_graph_startup(path)?`.
pub(in crate::local) fn lock_graph_startup(path: &Path) -> Result<GraphStartupLock> {
    let canonical_path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mut lock_name = canonical_path.into_os_string();
    lock_name.push(".startup.lock");
    // Keep the lock file: removing it would let another opener lock a different inode.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_name)?;
    lock.try_lock().map_err(|error| {
        DbError::invalid_value(
            format!("{}: {error}", Path::new(&lock_name).display()),
            "exclusive graph startup lock; another startup must finish first",
        )
    })?;
    Ok(GraphStartupLock(lock))
}

/// Disk probe and checkpoint seam shared by startup compaction and the startup
/// checkpoint, so both see the same free space and checkpoint outcome.
pub(in crate::local) trait StartupCheckpointEnvironment {
    fn available_bytes(&self, directory: &Path) -> Result<u64>;

    fn checkpoint(&self, checkpoint: impl FnOnce() -> Result<()>) -> Result<()> {
        checkpoint()
    }

    #[cfg(test)]
    fn before_verify(&self, _path: &Path) -> Result<()> {
        Ok(())
    }

    #[cfg(test)]
    fn after_swap(&self) -> Result<()> {
        Ok(())
    }
}

pub(in crate::local) struct SystemStartupCheckpointEnvironment;

impl StartupCheckpointEnvironment for SystemStartupCheckpointEnvironment {
    fn available_bytes(&self, directory: &Path) -> Result<u64> {
        available_disk_bytes(directory)
    }
}

struct GraphFileUsage {
    file_bytes: u64,
    used_bytes: u64,
}

impl GraphFileUsage {
    fn read(graph: &GrafeoDB) -> Result<Self> {
        let file = graph.file_manager().ok_or_else(|| {
            DbError::invalid_value(
                format!("{:?}", graph.path()),
                "persistent Grafeo file manager",
            )
        })?;
        let pages = file.image_stats().map_err(graph_error)?.pages;
        // ImageStats excludes the file header and two database headers.
        let used_bytes = pages
            .saturating_add(3)
            .saturating_mul(u64::from(file.file_header().page_size));
        Ok(Self {
            file_bytes: file.file_size().map_err(graph_error)?,
            used_bytes,
        })
    }

    fn exceeds_threshold(&self) -> bool {
        u128::from(self.file_bytes.saturating_sub(self.used_bytes)) * 100
            > u128::from(self.file_bytes) * u128::from(GRAPH_FREE_PERCENT_THRESHOLD)
    }
}

struct PackedGraphCopy {
    directory: tempfile::TempDir,
    original_path: PathBuf,
    wal_path: PathBuf,
    before_bytes: u64,
    after_bytes: u64,
}

/// Packs eligible files before runtime shares the handle. For example, runtime
/// calls `compact_graph_on_startup(graph, &config, environment)?` immediately after replay.
pub(in crate::local) fn compact_graph_on_startup(
    graph: GrafeoDB,
    config: &Config,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<GrafeoDB> {
    if let Err(error) = graph
        .file_manager()
        .map_or(Ok(()), |file| remove_interrupted_copies(file.path()))
    {
        tracing::warn!(target: "db-core::startup", event = "graph_compaction_cleanup_failed", %error);
    }
    match prepare_packed_copy(&graph, environment) {
        Ok(Some(copy)) => install_packed_copy(graph, config, copy, environment),
        Ok(None) => Ok(graph),
        Err(error) => {
            tracing::warn!(target: "db-core::startup", event = "graph_compaction_failed", %error);
            Ok(graph)
        }
    }
}

/// Staging folders carry the graph's file name, so the startup lock proves nobody else uses them.
fn staging_prefix(graph_path: &Path) -> String {
    let name = graph_path.file_name().unwrap_or_default();
    format!("{STAGING_PREFIX}{}-", name.to_string_lossy())
}

/// Removes copies that a killed start left behind. A folder that still holds the original
/// stays: after a failed rollback it is the only intact graph.
fn remove_interrupted_copies(graph_path: &Path) -> Result<()> {
    let prefix = staging_prefix(graph_path);
    for entry in fs::read_dir(parent_directory(graph_path))? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with(&prefix) || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        if path.join(ORIGINAL_BACKUP).try_exists()? && !path.join(SWAP_IN_PROGRESS).try_exists()? {
            tracing::warn!(target: "db-core::startup", event = "graph_compaction_backup_kept", backup = %path.display());
            continue;
        }
        fs::remove_dir_all(&path)?;
        tracing::info!(target: "db-core::startup", event = "graph_compaction_leftover_removed", path = %path.display());
    }
    Ok(())
}

fn prepare_packed_copy(
    graph: &GrafeoDB,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<Option<PackedGraphCopy>> {
    if !graph_is_eligible(graph, environment)? {
        return Ok(None);
    }
    environment.checkpoint(|| {
        // Typed I/O errors match what the startup checkpoint reports through the seam.
        graph.wal_checkpoint().map_err(|error| match error {
            grafeo::Error::Io(error) => DbError::Io(error),
            error => graph_error(error),
        })
    })?;
    // Replay can change occupancy; the checkpoint can also reclaim space itself.
    if !graph_is_eligible(graph, environment)? {
        return Ok(None);
    }
    stage_packed_copy(graph, environment).map(Some)
}

fn graph_is_eligible(
    graph: &GrafeoDB,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<bool> {
    let usage = GraphFileUsage::read(graph)?;
    if !usage.exceeds_threshold() {
        tracing::info!(target: "db-core::startup", event = "graph_compaction_skipped", reason = "below_threshold",
            before_bytes = usage.file_bytes, after_bytes = usage.file_bytes, used_bytes = usage.used_bytes);
        return Ok(false);
    }
    let file = graph
        .file_manager()
        .ok_or_else(|| DbError::invalid_value("None", "persistent Grafeo file manager"))?;
    copy_fits_disk(file.path(), &usage, environment)
}

fn copy_fits_disk(
    path: &Path,
    usage: &GraphFileUsage,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<bool> {
    let available_bytes = environment.available_bytes(parent_directory(path))?;
    // The whole current file is a conservative upper bound for a packed copy.
    let required_bytes = usage.file_bytes.saturating_add(GRAPH_COPY_MARGIN_BYTES);
    if available_bytes >= required_bytes {
        return Ok(true);
    }
    tracing::warn!(target: "db-core::startup", event = "graph_compaction_skipped", reason = "insufficient_disk",
        available_bytes, required_bytes, before_bytes = usage.file_bytes, after_bytes = usage.file_bytes);
    Ok(false)
}

fn stage_packed_copy(
    graph: &GrafeoDB,
    _environment: &impl StartupCheckpointEnvironment,
) -> Result<PackedGraphCopy> {
    let file = graph
        .file_manager()
        .ok_or_else(|| DbError::invalid_value("None", "persistent Grafeo file manager"))?;
    let directory = tempfile::Builder::new()
        .prefix(&staging_prefix(file.path()))
        .tempdir_in(parent_directory(file.path()))?;
    let packed_path = directory.path().join("packed.grafeo");
    block_copy::copy_blocks(&file, &packed_path)?;
    fs::set_permissions(&packed_path, fs::metadata(file.path())?.permissions())?;
    File::options().write(true).open(&packed_path)?.sync_all()?;
    #[cfg(test)]
    _environment.before_verify(&packed_path)?;
    verify_packed_copy(graph, &packed_path)?;
    let after_bytes = fs::metadata(&packed_path)?.len();
    let before_bytes = file.file_size().map_err(graph_error)?;
    Ok(PackedGraphCopy {
        directory,
        original_path: file.path().to_owned(),
        wal_path: file.sidecar_wal_path(),
        before_bytes,
        after_bytes,
    })
}

fn verify_packed_copy(graph: &GrafeoDB, path: &Path) -> Result<()> {
    let copy = GrafeoDB::with_config(Config::read_only(path).without_max_property_size())
        .map_err(graph_error)?;
    let original = graph.info().map_err(graph_error)?;
    let packed = copy.info().map_err(graph_error)?;
    if (original.node_count, original.edge_count) != (packed.node_count, packed.edge_count) {
        return Err(DbError::invalid_value(
            format!(
                "{}: nodes={}, edges={}",
                path.display(),
                packed.node_count,
                packed.edge_count
            ),
            format!(
                "nodes={}, edges={}",
                original.node_count, original.edge_count
            ),
        ));
    }
    copy.close().map_err(graph_error)
}

fn install_packed_copy(
    graph: GrafeoDB,
    config: &Config,
    copy: PackedGraphCopy,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<GrafeoDB> {
    // close() checkpoints, closes WAL handles and removes the old database's WAL.
    // No old handle may survive the rename and later checkpoint over the new file.
    let closed = graph.close().map_err(graph_error);
    drop(graph);
    if let Err(error) = closed {
        tracing::warn!(target: "db-core::startup", event = "graph_compaction_failed", %error);
        return GrafeoDB::with_config(config.clone()).map_err(graph_error);
    }
    replace_and_reopen(config, copy, environment)
}

fn replace_and_reopen(
    config: &Config,
    copy: PackedGraphCopy,
    environment: &impl StartupCheckpointEnvironment,
) -> Result<GrafeoDB> {
    let mut swapped = false;
    let result = swap_packed_copy(config, &copy, &mut swapped, environment);
    match result {
        Ok(graph) => {
            tracing::info!(target: "db-core::startup", event = "graph_compaction_completed", before_bytes = copy.before_bytes, after_bytes = copy.after_bytes);
            Ok(graph)
        }
        Err(error) => {
            tracing::warn!(target: "db-core::startup", event = "graph_compaction_failed", %error, swapped);
            if let Err(error) = restore_original(&copy, swapped) {
                tracing::error!(target: "db-core::startup", event = "graph_compaction_rollback_failed", %error, backup = %copy.directory.path().display());
                let _ = fs::remove_file(copy.directory.path().join(SWAP_IN_PROGRESS));
                let _ = copy.directory.keep();
            }
            GrafeoDB::with_config(config.clone()).map_err(graph_error)
        }
    }
}

fn swap_packed_copy(
    config: &Config,
    copy: &PackedGraphCopy,
    swapped: &mut bool,
    _environment: &impl StartupCheckpointEnvironment,
) -> Result<GrafeoDB> {
    // A retained backup-chain WAL belongs to the old database id: leave it alone.
    if copy.wal_path.try_exists()? {
        return Err(DbError::invalid_value(
            copy.wal_path.display().to_string(),
            "WAL retired by Grafeo close before graph replacement",
        ));
    }
    fs::write(copy.directory.path().join(SWAP_IN_PROGRESS), "")?;
    fs::hard_link(
        &copy.original_path,
        copy.directory.path().join(ORIGINAL_BACKUP),
    )?;
    sync_directory(copy.directory.path())?;
    sync_directory(parent_directory(&copy.original_path))?;
    fs::rename(
        copy.directory.path().join("packed.grafeo"),
        &copy.original_path,
    )?;
    *swapped = true;
    sync_directory(parent_directory(&copy.original_path))?;
    #[cfg(test)]
    _environment.after_swap()?;
    GrafeoDB::with_config(config.clone()).map_err(graph_error)
}

fn restore_original(copy: &PackedGraphCopy, swapped: bool) -> Result<()> {
    if !swapped {
        return Ok(());
    }
    // A failed open may have created a WAL for the packed database's new id.
    if copy.wal_path.try_exists()? {
        fs::rename(&copy.wal_path, copy.directory.path().join("rejected.wal"))?;
    }
    fs::rename(
        copy.directory.path().join(ORIGINAL_BACKUP),
        &copy.original_path,
    )?;
    sync_directory(parent_directory(&copy.original_path))
}

/// Finds the volume directory; e.g. `parent_directory(Path::new("graph.grafeo"))` is `.`.
pub(in crate::local) fn parent_directory(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn graph_error(error: grafeo::Error) -> DbError {
    DbError::Grafeo(error.to_string())
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)?.sync_all().map_err(DbError::from)
}

#[cfg(not(unix))]
fn sync_directory(path: &Path) -> Result<()> {
    // Skip packing when the platform cannot provide the directory durability fence.
    Err(DbError::invalid_value(
        path.display().to_string(),
        "supported directory fsync for atomic graph replacement",
    ))
}

#[cfg(unix)]
/// Probes free bytes on a volume; e.g. `available_disk_bytes(Path::new("."))?`.
pub(in crate::local) fn available_disk_bytes(directory: &Path) -> Result<u64> {
    let output = std::process::Command::new("df")
        .args(["-P", "-k"])
        .arg(directory)
        .env("LC_ALL", "C")
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let available_kib = stdout
        .lines()
        .last()
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|value| value.parse::<u64>().ok());
    if !output.status.success() || available_kib.is_none() {
        return Err(DbError::invalid_value(
            format!(
                "df for {}: {stdout}; {}",
                directory.display(),
                String::from_utf8_lossy(&output.stderr)
            ),
            "successful POSIX df -P -k output with available KiB",
        ));
    }
    Ok(available_kib.unwrap_or_default().saturating_mul(1024))
}

#[cfg(not(unix))]
/// Reports unsupported probing; e.g. `available_disk_bytes(Path::new("."))` returns an error.
pub(in crate::local) fn available_disk_bytes(directory: &Path) -> Result<u64> {
    Err(DbError::invalid_value(
        directory.display().to_string(),
        "supported free-space probe for graph compaction",
    ))
}

#[cfg(test)]
mod tests;
