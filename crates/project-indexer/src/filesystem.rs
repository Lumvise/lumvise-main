//! Filesystem adapter: scoped inventory, project ignore rules and one stable content read.

mod inventory;

use crate::source::{invalid, validate_path};
use crate::{
    FileRead, FileStamp, ProjectSource, ScanError, ScanScope, SourceEntry, SourceFileReader,
};
use std::fs::{File, Metadata};
use std::path::{Path, PathBuf};

/// Reads one canonical project root. Example: `FilesystemProjectSource::open(".")`.
/// Ignores generated/build directories and honors the user-wide `~/.lumvise/lumignore`
/// plus project `.gitignore`/`.lumignore` files. Symlinks are excluded; metadata
/// shortcuts require Unix change timestamps.
pub struct FilesystemProjectSource {
    root: PathBuf,
    user_ignore: Option<PathBuf>,
}

/// The user-wide ignore file every project honors, in gitignore syntax with patterns
/// relative to each project root: `$LUMVISE_STATE_ROOT/lumignore`, else `~/.lumvise/lumignore`.
pub fn user_ignore_file() -> Option<PathBuf> {
    let state_root = std::env::var_os("LUMVISE_STATE_ROOT")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .or_else(|| std::env::var_os("USERPROFILE").filter(|value| !value.is_empty()))
                .map(|home| PathBuf::from(home).join(".lumvise"))
        })?;
    Some(state_root.join("lumignore"))
}

impl FilesystemProjectSource {
    /// Opens the source boundary after validating its root.
    pub fn open(root: impl AsRef<Path>) -> Result<Self, ScanError> {
        let root = root
            .as_ref()
            .canonicalize()
            .map_err(|error| path_error(root.as_ref(), error))?;
        if !root.is_dir() {
            return Err(invalid(
                root.display().to_string(),
                "expected project directory",
            ));
        }
        Ok(Self {
            root,
            user_ignore: user_ignore_file(),
        })
    }

    /// Replaces the user-wide ignore file, e.g. a fixture path in tests; `None` disables it.
    pub fn with_user_ignore(mut self, path: Option<PathBuf>) -> Self {
        self.user_ignore = path;
        self
    }

    /// Returns the canonical root for publication identity.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Applies inventory exclusions to an event, including deleted paths.
    /// Example: `source.ignores_event_path(&root.join("target/a"), false)`.
    pub fn ignores_event_path(&self, path: &Path, directory: bool) -> Result<bool, ScanError> {
        let mut inventory =
            inventory::ProjectInventory::new(&self.root, self.user_ignore.as_deref());
        inventory.ignores_event_path(path, directory)
    }

    fn source_path(&self, path: &str) -> Result<PathBuf, ScanError> {
        validate_path(path)?;
        if has_symlink(&self.root, path)? {
            return Err(invalid(
                path,
                "expected regular project file without symlink ancestors",
            ));
        }
        Ok(self.root.join(path))
    }
}

impl ProjectSource for FilesystemProjectSource {
    fn inventory(&self, scope: &ScanScope) -> Result<Vec<SourceEntry>, ScanError> {
        self.inventory_with_failures(scope)
            .map(|(entries, _)| entries)
    }

    fn inventory_with_failures(
        &self,
        scope: &ScanScope,
    ) -> Result<(Vec<SourceEntry>, Vec<ScanError>), ScanError> {
        inventory::ProjectInventory::new(&self.root, self.user_ignore.as_deref()).collect(scope)
    }

    fn read_file(&self, path: &str) -> Result<FileRead, ScanError> {
        let mut bytes = Vec::new();
        let stamp = self.with_file_reader(path, &mut |reader| {
            reader.read_to_end(&mut bytes).map_err(|error| {
                invalid(path, format!("{error}; expected readable project source"))
            })?;
            Ok(())
        })?;
        Ok(FileRead { bytes, stamp })
    }

    fn with_file_reader(
        &self,
        path: &str,
        visitor: &mut dyn FnMut(&mut dyn SourceFileReader) -> Result<(), ScanError>,
    ) -> Result<Option<FileStamp>, ScanError> {
        read_stable_file(&self.source_path(path)?, visitor)
    }
}

fn read_stable_file(
    path: &Path,
    visitor: &mut dyn FnMut(&mut dyn SourceFileReader) -> Result<(), ScanError>,
) -> Result<Option<FileStamp>, ScanError> {
    let mut file = File::open(path).map_err(|error| path_error(path, error))?;
    let before = file.metadata().map_err(|error| path_error(path, error))?;
    if !before.is_file() {
        return Err(path_error(path, "expected regular file"));
    }
    visitor(&mut file)?;
    let after = file.metadata().map_err(|error| path_error(path, error))?;
    if !stable_metadata(&before, &after) {
        return Err(path_error(
            path,
            "file changed during read; expected stable content, retry scan",
        ));
    }
    Ok(metadata_stamp(&after))
}

fn stable_metadata(before: &Metadata, after: &Metadata) -> bool {
    before.len() == after.len()
        && before.modified().ok() == after.modified().ok()
        && metadata_stamp(before) == metadata_stamp(after)
}

fn metadata_stamp(metadata: &Metadata) -> Option<FileStamp> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // Without the device: an external disk can get another number after a restart.
        let fields = [
            metadata.ino(),
            metadata.len(),
            metadata.mtime() as u64,
            metadata.mtime_nsec() as u64,
            metadata.ctime() as u64,
            metadata.ctime_nsec() as u64,
        ];
        Some(FileStamp(
            fields.into_iter().flat_map(u64::to_le_bytes).collect(),
        ))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

fn has_symlink(root: &Path, relative: &str) -> Result<bool, ScanError> {
    let mut current = root.to_path_buf();
    for part in relative.split('/') {
        current.push(part);
        match current.symlink_metadata() {
            Ok(metadata) if metadata.is_symlink() => return Ok(true),
            Ok(_) => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(path_error(&current, error)),
        }
    }
    Ok(false)
}

fn path_error(path: &Path, error: impl std::fmt::Display) -> ScanError {
    invalid(
        path.display().to_string(),
        format!("{error}; expected readable project source"),
    )
}
