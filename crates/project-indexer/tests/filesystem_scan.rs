use lumvise_project_indexer::{
    FilesystemProjectSource, ParsedFile, ProjectFileParser, ProjectIndexer, ProjectSource,
    ScanError, ScanScope, SourceKind,
};
use std::fs;

struct FakeByteParser;
impl ProjectFileParser for FakeByteParser {
    fn parse(&mut self, _: &str, _: &[u8]) -> Result<ParsedFile, ScanError> {
        Ok(ParsedFile::default())
    }
}
fn paths(paths: &[&str]) -> ScanScope {
    ScanScope::Paths(paths.iter().map(|path| (*path).to_owned()).collect())
}

#[test]
fn full_and_scoped_inventory_honor_the_same_nested_project_ignores() {
    let root = tempfile::tempdir().unwrap();
    for directory in ["src", "ignored", "generated", "target"] {
        fs::create_dir(root.path().join(directory)).unwrap();
    }
    fs::write(
        root.path().join(".gitignore"),
        "/generated/\n/src/root-only.rs\n",
    )
    .unwrap();
    fs::write(root.path().join(".lumignore"), "ignored/\n").unwrap();
    fs::write(root.path().join("src/.lumignore"), "skip.rs\n").unwrap();
    for path in [
        "src/a.rs",
        "src/skip.rs",
        "src/root-only.rs",
        "ignored/x.rs",
        "generated/x.rs",
        "target/x.rs",
    ] {
        fs::write(root.path().join(path), "fn a() {}\n").unwrap();
    }
    let source = FilesystemProjectSource::open(root.path()).unwrap();
    assert_eq!(source.root(), root.path().canonicalize().unwrap());
    let full = source.inventory(&ScanScope::Full).unwrap();
    assert!(full.iter().any(|entry| entry.path == "src/a.rs"));
    assert!(!full.iter().any(|entry| entry.path.ends_with("x.rs")
        || entry.path.ends_with("skip.rs")
        || entry.path.ends_with("root-only.rs")));
    let scoped = source.inventory(&paths(&["src"])).unwrap();
    assert_eq!(
        full.into_iter()
            .filter(|entry| entry.path == "src" || entry.path.starts_with("src/"))
            .collect::<Vec<_>>(),
        scoped
    );
    for ignored in [
        "src/skip.rs",
        "src/root-only.rs",
        "ignored/x.rs",
        "generated/x.rs",
        "target/x.rs",
    ] {
        assert!(
            !source
                .inventory(&paths(&[ignored]))
                .unwrap()
                .iter()
                .any(|entry| entry.kind == SourceKind::File)
        );
    }
}

#[test]
fn scoped_inventory_supplies_ancestors_without_reading_unrelated_files() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("src/nested")).unwrap();
    fs::write(root.path().join("src/nested/a.rs"), "one").unwrap();
    fs::write(root.path().join("src/b.rs"), "two").unwrap();
    let source = FilesystemProjectSource::open(root.path()).unwrap();
    let selected = source.inventory(&paths(&["src/nested/a.rs"])).unwrap();
    assert_eq!(
        selected
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["src", "src/nested", "src/nested/a.rs"]
    );
    assert_eq!(source.read_file("src/nested/a.rs").unwrap().bytes, b"one");
    assert!(source.read_file("src").is_err());
    assert!(source.read_file("../outside").is_err());
}

#[test]
fn event_filter_reuses_nested_and_user_ignore_rules_for_existing_and_deleted_paths() {
    let root = tempfile::tempdir().unwrap();
    let user = tempfile::NamedTempFile::new().unwrap();
    fs::write(user.path(), "user-only.rs\n").unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(root.path().join("src/.lumignore"), "skip.rs\n").unwrap();
    fs::write(root.path().join(".gitignore"), "generated/\n").unwrap();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(Some(user.path().to_owned()));
    for relative in [
        "src/skip.rs",
        "target/gone.rs",
        "user-only.rs",
        "generated/gone.rs",
    ] {
        assert!(
            source
                .ignores_event_path(&source.root().join(relative), false)
                .unwrap(),
            "{relative}"
        );
    }
    assert!(
        !source
            .ignores_event_path(&source.root().join("src/kept.rs"), false)
            .unwrap()
    );
    assert!(!source.ignores_event_path(source.root(), true).unwrap());
    assert!(
        source
            .ignores_event_path(std::path::Path::new("/outside.rs"), false)
            .is_err()
    );
}

#[cfg(unix)]
#[test]
fn same_length_and_restored_mtime_change_still_invalidates_source_cache() {
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("a.rs");
    fs::write(&file, "one").unwrap();
    let modified = file.metadata().unwrap().modified().unwrap();
    let source = FilesystemProjectSource::open(root.path()).unwrap();
    let mut indexer = ProjectIndexer::new(source, FakeByteParser);
    let initial = indexer.prepare(ScanScope::Full).unwrap();
    let digest = initial.changed_files().next().unwrap().digest;
    indexer.commit(initial).unwrap();
    assert_eq!(
        indexer
            .prepare(ScanScope::Full)
            .unwrap()
            .metrics()
            .files_read,
        0
    );
    fs::write(&file, "two").unwrap();
    fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(fs::FileTimes::new().set_modified(modified))
        .unwrap();
    let changed = indexer.prepare(paths(&["a.rs"])).unwrap();
    assert_eq!(changed.metrics().files_read, 1);
    assert_ne!(changed.changed_files().next().unwrap().digest, digest);
}

#[cfg(unix)]
#[test]
fn symlink_files_and_directory_ancestors_never_escape_the_project() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("external.rs"), "external").unwrap();
    symlink(outside.path(), root.path().join("linked")).unwrap();
    symlink(
        outside.path().join("external.rs"),
        root.path().join("linked.rs"),
    )
    .unwrap();
    let source = FilesystemProjectSource::open(root.path()).unwrap();
    assert!(source.inventory(&ScanScope::Full).unwrap().is_empty());
    assert!(
        source
            .inventory(&paths(&["linked/external.rs"]))
            .unwrap()
            .is_empty()
    );
    assert!(source.read_file("linked/external.rs").is_err());
    assert!(source.read_file("linked.rs").is_err());
}

#[test]
fn ignore_file_change_reconciles_the_affected_subtree() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(root.path().join("src/a.rs"), "one").unwrap();
    fs::write(root.path().join("src/.lumignore"), "").unwrap();
    let source = FilesystemProjectSource::open(root.path()).unwrap();
    let mut indexer = ProjectIndexer::new(source, FakeByteParser);
    let initial = indexer.prepare(ScanScope::Full).unwrap();
    indexer.commit(initial).unwrap();
    fs::write(root.path().join("src/.lumignore"), "a.rs\n").unwrap();
    let ignored = indexer.prepare(paths(&["src/.lumignore"])).unwrap();
    assert_eq!(ignored.removed_paths().collect::<Vec<_>>(), ["src/a.rs"]);
    indexer.commit(ignored).unwrap();
    fs::write(root.path().join(".gitignore"), "src/\n").unwrap();
    let ignored = indexer.prepare(paths(&[".gitignore"])).unwrap();
    assert_eq!(
        ignored.removed_paths().collect::<Vec<_>>(),
        ["src", "src/.lumignore"]
    );
}

#[test]
#[ignore = "filesystem scan evidence; run in release with --ignored --nocapture; parser is a named fake"]
fn filesystem_work_for_ten_thousand_files_and_one_changed_path() {
    let root = tempfile::tempdir().unwrap();
    for index in 0..10_000 {
        fs::write(root.path().join(format!("{index}.rs")), "fn example() {}\n").unwrap();
    }
    let source = FilesystemProjectSource::open(root.path()).unwrap();
    let mut indexer = ProjectIndexer::new(source, FakeByteParser);
    for (label, scope) in [
        ("initial", ScanScope::Full),
        ("unchanged", ScanScope::Full),
        ("one_change", paths(&["42.rs"])),
    ] {
        if label == "one_change" {
            fs::write(root.path().join("42.rs"), "fn changed() {}\n").unwrap();
        }
        let started = std::time::Instant::now();
        let scan = indexer.prepare(scope).unwrap();
        let elapsed_us = started.elapsed().as_micros();
        let work = scan.metrics();
        eprintln!(
            "{{\"workload\":\"filesystem_10k_fake_parser\",\"case\":\"{label}\",\"elapsed_us\":{elapsed_us},\"reads\":{},\"parses\":{}}}",
            work.files_read, work.files_parsed
        );
        if label == "one_change" {
            assert_eq!((work.files_read, work.files_parsed), (1, 1));
        }
        indexer.commit(scan).unwrap();
    }
}

#[test]
fn user_wide_ignore_file_applies_to_every_project_and_projects_can_reinclude() {
    let state = tempfile::tempdir().unwrap();
    let user_ignore = state.path().join("lumignore");
    fs::write(&user_ignore, "*.log\nvendor/\n").unwrap();
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("vendor")).unwrap();
    fs::create_dir_all(root.path().join("src")).unwrap();
    for path in ["src/a.rs", "src/run.log", "keep.log", "vendor/lib.rs"] {
        fs::write(root.path().join(path), "x").unwrap();
    }
    fs::write(root.path().join(".lumignore"), "!keep.log\n").unwrap();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(Some(user_ignore));
    let mut full: Vec<_> = source
        .inventory(&ScanScope::Full)
        .unwrap()
        .into_iter()
        .filter(|entry| entry.kind == SourceKind::File)
        .map(|entry| entry.path)
        .collect();
    full.sort();
    assert_eq!(full, [".lumignore", "keep.log", "src/a.rs"]);
    let scoped = source.inventory(&paths(&["vendor/lib.rs"])).unwrap();
    assert!(scoped.is_empty());
}

#[test]
fn missing_user_wide_ignore_file_changes_nothing() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.log"), "x").unwrap();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(Some(root.path().join("absent/lumignore")));
    let full = source.inventory(&ScanScope::Full).unwrap();
    assert!(full.iter().any(|entry| entry.path == "a.log"));
}

#[cfg(unix)]
fn utf8_sibling_repository() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("src")).unwrap();
    fs::write(root.path().join("src/.lumignore"), "skip.rs\n").unwrap();
    for path in ["sibling.rs", "bad-�-name.rs", "skip.rs"] {
        fs::write(root.path().join("src").join(path), "fn healthy() {}\n").unwrap();
    }
    root
}

// APFS rejects these names with EILSEQ; Linux exercises the real directory walk.
#[cfg(target_os = "linux")]
fn non_utf8_repository() -> tempfile::TempDir {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let root = utf8_sibling_repository();
    fs::write(
        root.path()
            .join("src")
            .join(OsStr::from_bytes(b"bad-\xff-name.rs")),
        "fn invalid_name() {}",
    )
    .unwrap();
    let directory = root
        .path()
        .join("src")
        .join(OsStr::from_bytes(b"bad-\xfe-dir"));
    fs::create_dir(&directory).unwrap();
    fs::write(directory.join("hidden.rs"), "fn hidden() {}").unwrap();
    root
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_entries_are_diagnostics_and_never_replace_valid_lossy_name_siblings() {
    let root = non_utf8_repository();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(None);
    let (entries, failures) = source.inventory_with_failures(&ScanScope::Full).unwrap();
    assert_eq!(
        failures
            .iter()
            .map(|failure| failure.path.as_str())
            .collect::<Vec<_>>(),
        ["src/bad-�-dir", "src/bad-�-name.rs"]
    );
    assert!(
        failures
            .iter()
            .all(|failure| failure.reason.contains("expected UTF-8 relative path"))
    );
    let accepted: Vec<_> = entries.iter().map(|entry| entry.path.as_str()).collect();
    assert_eq!(
        accepted,
        [
            "src",
            "src/.lumignore",
            "src/bad-�-name.rs",
            "src/sibling.rs"
        ]
    );
    assert_eq!(source.inventory(&ScanScope::Full).unwrap(), entries);
}

#[cfg(target_os = "linux")]
#[test]
fn full_and_scoped_scans_index_healthy_siblings_and_do_not_cache_diagnostic_paths() {
    for scope in [ScanScope::Full, paths(&["src"])] {
        let root = non_utf8_repository();
        let source = FilesystemProjectSource::open(root.path())
            .unwrap()
            .with_user_ignore(None);
        let mut indexer = ProjectIndexer::new(
            source,
            lumvise_project_indexer::TreeSitterProjectParser::default(),
        );
        let scan = indexer.prepare(scope.clone()).unwrap();
        assert_eq!(scan.failures().len(), 2);
        assert_eq!(
            scan.changed_files()
                .map(|file| file.parsed.definitions.len())
                .sum::<usize>(),
            2
        );
        indexer.commit(scan).unwrap();
        remove_non_utf8_entries(root.path());
        let next = indexer.prepare_resilient(scope, |_| Ok(())).unwrap();
        assert!(next.failures().is_empty());
        assert!(next.removed_paths().next().is_none());
        assert!(!next.needs_publication());
    }
}

#[cfg(target_os = "linux")]
fn remove_non_utf8_entries(root: &std::path::Path) {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    fs::remove_file(
        root.join("src")
            .join(OsStr::from_bytes(b"bad-\xff-name.rs")),
    )
    .unwrap();
    fs::remove_dir_all(root.join("src").join(OsStr::from_bytes(b"bad-\xfe-dir"))).unwrap();
}

#[cfg(unix)]
#[test]
fn event_filter_ignores_non_utf8_paths_and_symlinks_without_consulting_lossy_names() {
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };
    let root = utf8_sibling_repository();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(None);
    let invalid = source
        .root()
        .join("src")
        .join(OsStr::from_bytes(b"bad-\xfe-dir"));
    symlink(root.path(), source.root().join("src/linked")).unwrap();
    assert!(source.ignores_event_path(&invalid, true).unwrap());
    assert!(
        source
            .ignores_event_path(&invalid.join("hidden.rs"), false)
            .unwrap()
    );
    assert!(
        source
            .ignores_event_path(&source.root().join("src/linked/gone.rs"), false)
            .unwrap()
    );
    assert!(
        source
            .ignores_event_path(&source.root().join("src/skip.rs"), false)
            .unwrap()
    );
    assert!(
        !source
            .ignores_event_path(&source.root().join("src/sibling.rs"), false)
            .unwrap()
    );
}

#[test]
fn streaming_visitors_keep_the_existing_stable_metadata_check() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("changing.rs");
    fs::write(&path, "before").unwrap();
    let source = FilesystemProjectSource::open(root.path())
        .unwrap()
        .with_user_ignore(None);
    let error = source
        .with_file_reader("changing.rs", &mut |_| {
            fs::write(&path, "longer after").unwrap();
            Ok(())
        })
        .unwrap_err();
    assert!(error.reason.contains("file changed during read"));
}
