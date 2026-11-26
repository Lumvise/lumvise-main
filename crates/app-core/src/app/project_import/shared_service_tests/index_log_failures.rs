use super::*;
use std::os::unix::fs::PermissionsExt;

struct UnreadableImportFiles(Vec<PathBuf>);

impl UnreadableImportFiles {
    fn create(root: &Path) -> Self {
        let paths = ["locked-one.rs", "locked-two.rs"].map(|name| root.join(name));
        for path in &paths {
            std::fs::write(path, "fn locked() {}\n").unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        Self(paths.into())
    }
}

impl Drop for UnreadableImportFiles {
    fn drop(&mut self) {
        for path in &self.0 {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
}

#[test]
fn import_latest_index_log_reports_both_unreadable_files() {
    let host = SharedImportHost::new(Arc::new(LocalPersistence::in_memory().unwrap()), "client");
    let root = checkout();
    let _unreadable = UnreadableImportFiles::create(root.path());
    host.import(root.path()).unwrap();
    let latest = latest_index_log(&host);
    assert_eq!(latest["metrics"]["failures"], 2, "{latest}");
    let failures = latest["failures"]
        .as_array()
        .expect("stored failure details");
    assert_eq!(failures.len(), 2);
    assert_permission_failures(failures);
}

fn assert_permission_failures(failures: &[Value]) {
    let paths: BTreeSet<_> = failures
        .iter()
        .map(|failure| failure["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, BTreeSet::from(["locked-one.rs", "locked-two.rs"]));
    assert!(
        failures.iter().all(|failure| failure["reason"]
            .as_str()
            .unwrap()
            .contains("Permission denied")),
        "{failures:?}"
    );
}
