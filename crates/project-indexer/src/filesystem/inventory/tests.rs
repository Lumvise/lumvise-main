use super::*;
use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt};

#[test]
fn raw_non_utf8_paths_report_diagnostics_before_io_and_preserve_utf8_siblings() {
    let root = tempfile::tempdir().unwrap();
    for name in ["sibling.rs", "bad-�-name.rs"] {
        fs::write(root.path().join(name), "fn healthy() {}\n").unwrap();
    }
    let mut inventory = ProjectInventory::new(root.path(), None);
    // Exercise the guard with raw paths even on APFS, which cannot store these names.
    for name in [b"bad-\xff-name.rs".as_slice(), b"bad-\xfe-dir"] {
        inventory
            .visit(&root.path().join(OsStr::from_bytes(name)))
            .unwrap();
    }
    let (entries, failures) = inventory.collect(&ScanScope::Full).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect::<Vec<_>>(),
        ["bad-�-name.rs", "sibling.rs"]
    );
    assert_eq!(
        failures
            .iter()
            .map(|failure| failure.path.as_str())
            .collect::<Vec<_>>(),
        ["bad-�-dir", "bad-�-name.rs"]
    );
    assert!(
        failures
            .iter()
            .all(|failure| failure.reason.contains("expected UTF-8 relative path"))
    );
}

#[test]
fn raw_non_utf8_events_are_excluded_without_touching_the_filesystem() {
    let root = Path::new("/unavailable-project-root");
    let mut inventory = ProjectInventory::new(root, None);
    let directory = root.join(OsStr::from_bytes(b"bad-\xfe-dir"));
    assert!(inventory.ignores_event_path(&directory, true).unwrap());
    assert!(
        inventory
            .ignores_event_path(&directory.join("hidden.rs"), false)
            .unwrap()
    );
    let file = root.join(OsStr::from_bytes(b"bad-\xff-name.rs"));
    assert!(inventory.ignores_event_path(&file, false).unwrap());
    assert!(
        inventory
            .ignores_event_path(Path::new("/outside-root"), false)
            .is_err()
    );
}

#[test]
fn only_directories_with_ignore_files_compile_their_own_policy() {
    let root = tempfile::tempdir().unwrap();
    let (plain, own) = (root.path().join("plain"), root.path().join("own"));
    for directory in [&plain, &own] {
        fs::create_dir(directory).unwrap();
    }
    fs::write(own.join(".lumignore"), "*.log\n").unwrap();
    let mut inventory = ProjectInventory::new(root.path(), None);
    for directory in [&plain, &own] {
        inventory.ensure_policy(directory).unwrap();
    }
    let shares_root = |directory: &Path| {
        Arc::ptr_eq(
            &inventory.policies[directory],
            &inventory.policies[root.path()],
        )
    };
    assert!(shares_root(&plain));
    assert!(!shares_root(&own));
}
