use super::{has_symlink, metadata_stamp, path_error};
use crate::source::{invalid, validate_path};
use crate::{ScanError, ScanScope, SourceEntry, SourceKind};
use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(all(test, unix))]
mod tests;

pub(super) struct ProjectInventory<'root> {
    root: &'root Path,
    user_ignore: Option<&'root Path>,
    policies: BTreeMap<PathBuf, Arc<(GitignoreBuilder, Gitignore)>>,
    entries: BTreeMap<String, SourceEntry>,
    failures: Vec<ScanError>,
}

impl<'root> ProjectInventory<'root> {
    pub(super) fn new(root: &'root Path, user_ignore: Option<&'root Path>) -> Self {
        Self {
            root,
            user_ignore,
            policies: BTreeMap::new(),
            entries: BTreeMap::new(),
            failures: Vec::new(),
        }
    }

    pub(super) fn collect(
        mut self,
        scope: &ScanScope,
    ) -> Result<(Vec<SourceEntry>, Vec<ScanError>), ScanError> {
        match scope {
            ScanScope::Full => self.visit_directory(self.root)?,
            ScanScope::Paths(paths) => {
                for path in paths {
                    validate_path(path)?;
                    if has_symlink(self.root, path)? {
                        continue;
                    }
                    self.visit(&self.root.join(path))?;
                    self.include_ancestors(path)?;
                }
            }
        }
        self.failures
            .sort_by(|left, right| left.path.cmp(&right.path));
        Ok((self.entries.into_values().collect(), self.failures))
    }

    pub(super) fn ignores_event_path(
        &mut self,
        absolute: &Path,
        directory: bool,
    ) -> Result<bool, ScanError> {
        if absolute == self.root {
            return Ok(false);
        }
        if self.non_utf8_relative(absolute)?.is_some() {
            return Ok(true);
        }
        let relative = self.relative(absolute)?;
        if has_symlink(self.root, &relative)? {
            return Ok(true);
        }
        self.ignored(absolute, &relative, directory)
    }

    fn visit(&mut self, absolute: &Path) -> Result<(), ScanError> {
        if let Some(path) = self.non_utf8_relative(absolute)? {
            self.failures.push(invalid(
                path,
                format!(
                    "skipped entry {:?}; expected UTF-8 relative path",
                    absolute.file_name()
                ),
            ));
            return Ok(());
        }
        let Some(entry) = self.source_entry(absolute)? else {
            return Ok(());
        };
        let directory = entry.kind == SourceKind::Directory;
        if self.entries.insert(entry.path.clone(), entry).is_some() {
            return Ok(());
        }
        if directory {
            self.visit_directory(absolute)?;
        }
        Ok(())
    }

    fn non_utf8_relative(&self, path: &Path) -> Result<Option<String>, ScanError> {
        let relative = path
            .strip_prefix(self.root)
            .map_err(|error| path_error(path, error))?;
        Ok(relative.to_str().is_none().then(|| {
            relative
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/")
        }))
    }

    fn source_entry(&mut self, absolute: &Path) -> Result<Option<SourceEntry>, ScanError> {
        let metadata = match absolute.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(path_error(absolute, error)),
        };
        if metadata.is_symlink() || (!metadata.is_dir() && !metadata.is_file()) {
            return Ok(None);
        }
        let path = self.relative(absolute)?;
        if self.ignored(absolute, &path, metadata.is_dir())? {
            return Ok(None);
        }
        let kind = if metadata.is_dir() {
            SourceKind::Directory
        } else {
            SourceKind::File
        };
        Ok(Some(SourceEntry {
            path,
            kind,
            stamp: metadata_stamp(&metadata),
        }))
    }

    fn visit_directory(&mut self, directory: &Path) -> Result<(), ScanError> {
        self.ensure_policy(directory)?;
        let entries = directory
            .read_dir()
            .map_err(|error| path_error(directory, error))?;
        for entry in entries {
            let entry = entry.map_err(|error| path_error(directory, error))?;
            self.visit(&entry.path())?;
        }
        Ok(())
    }

    fn include_ancestors(&mut self, path: &str) -> Result<(), ScanError> {
        let mut parent = Path::new(path).parent();
        while let Some(relative) = parent.filter(|path| !path.as_os_str().is_empty()) {
            let absolute = self.root.join(relative);
            let relative_text = self.relative(&absolute)?;
            if absolute.is_dir() && !self.ignored(&absolute, &relative_text, true)? {
                self.entries
                    .entry(relative_text.clone())
                    .or_insert(SourceEntry {
                        path: relative_text,
                        kind: SourceKind::Directory,
                        stamp: None,
                    });
            }
            parent = relative.parent();
        }
        Ok(())
    }

    fn relative(&self, path: &Path) -> Result<String, ScanError> {
        let relative = path
            .strip_prefix(self.root)
            .map_err(|error| path_error(path, error))?;
        let relative = relative
            .to_str()
            .ok_or_else(|| invalid(path.display().to_string(), "expected UTF-8 relative path"))?
            .replace(std::path::MAIN_SEPARATOR, "/");
        validate_path(&relative)?;
        Ok(relative)
    }

    fn ignored(
        &mut self,
        absolute: &Path,
        relative: &str,
        directory: bool,
    ) -> Result<bool, ScanError> {
        if relative.split('/').any(default_excluded) {
            return Ok(true);
        }
        let parent = absolute.parent().unwrap_or(self.root);
        self.ensure_policy(parent)?;
        Ok(self.policies[parent]
            .1
            .matched_path_or_any_parents(absolute, directory)
            .is_ignore())
    }

    fn ensure_policy(&mut self, directory: &Path) -> Result<(), ScanError> {
        if self.policies.contains_key(directory) {
            return Ok(());
        }
        let inherited = self.inherited_policy(directory)?;
        let mut ignore_files = Vec::new();
        for name in [".gitignore", ".lumignore"] {
            let path = directory.join(name);
            if path
                .try_exists()
                .map_err(|error| path_error(&path, error))?
            {
                ignore_files.push(path);
            }
        }
        // Compiling a policy dominates a scan, and most directories add no rules of their own.
        let policy = match inherited {
            Some(parent) if ignore_files.is_empty() => parent,
            inherited => {
                let mut builder = match inherited {
                    Some(parent) => parent.0.clone(),
                    None => self.root_builder()?,
                };
                for path in ignore_files {
                    add_ignore_file(&mut builder, &path)?;
                }
                let policy = builder
                    .build()
                    .map_err(|error| path_error(directory, error))?;
                Arc::new((builder, policy))
            }
        };
        self.policies.insert(directory.to_owned(), policy);
        Ok(())
    }

    fn root_builder(&self) -> Result<GitignoreBuilder, ScanError> {
        // User-wide rules come first, so a project's own ignore files can re-include paths.
        let mut builder = GitignoreBuilder::new(self.root);
        if let Some(user_ignore) = self.user_ignore {
            add_ignore_file(&mut builder, user_ignore)?;
        }
        Ok(builder)
    }

    fn inherited_policy(
        &mut self,
        directory: &Path,
    ) -> Result<Option<Arc<(GitignoreBuilder, Gitignore)>>, ScanError> {
        if directory == self.root {
            return Ok(None);
        }
        let parent = directory.parent().ok_or_else(|| {
            invalid(
                directory.display().to_string(),
                "expected directory within project root",
            )
        })?;
        self.ensure_policy(parent)?;
        Ok(Some(Arc::clone(&self.policies[parent])))
    }
}

fn add_ignore_file(builder: &mut GitignoreBuilder, path: &Path) -> Result<(), ScanError> {
    match path.try_exists() {
        Ok(false) => Ok(()),
        Err(error) => Err(path_error(path, error)),
        Ok(true) => builder
            .add(path)
            .map_or(Ok(()), |error| Err(path_error(path, error))),
    }
}

fn default_excluded(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | ".hg"
            | ".svn"
            | ".fastembed_cache"
            | ".lumvise"
            | ".lumwise"
            | ".scratch"
            | "target"
            | "node_modules"
            | "dist"
            | "build"
            | "__pycache__"
            | ".cache"
            | ".next"
            | ".turbo"
            | ".venv"
            | "venv"
            | "dist-electron"
            | "coverage"
    )
}
