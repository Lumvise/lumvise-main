use super::*;
use crate::connector_credential_file::load_or_create;
use lumvise_contracts::ConnectorCredential;
use std::fs;

fn set_test_dacl(path: &Path, sddl: &str) {
    let descriptor = PrivatePermissions::from_sddl(sddl).unwrap();
    let path = wide_path(path).unwrap();
    win32_result(unsafe {
        security::SetFileSecurityW(
            path.as_ptr(),
            security::DACL_SECURITY_INFORMATION | security::PROTECTED_DACL_SECURITY_INFORMATION,
            descriptor.descriptor.0,
        )
    })
    .unwrap();
}

#[test]
fn existing_public_directory_or_file_is_refused_without_repair_or_proof_disclosure() {
    for directory in [false, true] {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("private/connector");
        let secret = "c3".repeat(32);
        load_or_create(&path, || Ok(ConnectorCredential(secret.clone()))).unwrap();
        let widened = if directory {
            path.parent().unwrap()
        } else {
            &path
        };
        let sid = current_user_sid_text().unwrap();
        set_test_dacl(widened, &format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FR;;;WD)"));
        let error =
            load_or_create(&path, || panic!("existing proof must not be regenerated")).unwrap_err();
        assert!(error.contains("protected DACL"), "{error}");
        assert!(!error.contains(&secret));
        assert_eq!(fs::read_to_string(&path).unwrap(), secret);
        // Refusing the unsafe store must not silently tighten someone else's ACL.
        assert!(load_or_create(&path, || unreachable!()).is_err());
    }
}

#[test]
fn null_dacl_is_refused_instead_of_being_treated_as_private() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("private/connector");
    load_or_create(&path, || Ok(ConnectorCredential("a1".repeat(32)))).unwrap();
    set_test_dacl(&path, "D:NO_ACCESS_CONTROL");
    assert!(load_or_create(&path, || unreachable!()).is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), "a1".repeat(32));
}

#[test]
fn new_unicode_store_has_explicit_owner_only_protected_permissions() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("privat-秘密/connector-é");
    load_or_create(&path, || Ok(ConnectorCredential("a1".repeat(32)))).unwrap();
    for object in [path.parent().unwrap(), path.as_path()] {
        let descriptor = read_sddl(object);
        let sid = current_user_sid_text().unwrap();
        assert!(descriptor.contains(&format!("O:{sid}")), "{descriptor}");
        assert!(descriptor.contains("D:P"), "{descriptor}");
        assert_eq!(descriptor.matches("(A;").count(), 1, "{descriptor}");
        assert!(descriptor.contains(&format!(";;;{sid})")), "{descriptor}");
    }
}

fn read_sddl(path: &Path) -> String {
    use std::os::windows::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(filesystem::FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
        .unwrap();
    let descriptor = file_security_descriptor(&file).unwrap();
    let mut text = null_mut();
    win32_result(unsafe {
        authorization::ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor.0,
            1,
            security::OWNER_SECURITY_INFORMATION | security::DACL_SECURITY_INFORMATION,
            &mut text,
            null_mut(),
        )
    })
    .unwrap();
    unsafe { take_local_utf16(text) }.unwrap()
}

#[test]
fn windows_setup_waits_for_the_exclusive_std_file_lock() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("private/connector");
    let _directory = create_private_directory(path.parent().unwrap()).unwrap();
    let file = open_private_file(&path).unwrap();
    file.lock().unwrap();
    let second = open_private_file(&path).unwrap();
    assert!(matches!(
        second.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    let (completed, result) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            completed
                .send(load_or_create(&path, || {
                    Ok(ConnectorCredential("d4".repeat(32)))
                }))
                .unwrap()
        });
        assert!(
            result
                .recv_timeout(std::time::Duration::from_millis(50))
                .is_err()
        );
        drop(file);
        assert_eq!(
            result
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap()
                .0,
            "d4".repeat(32)
        );
    });
}

#[test]
fn windows_invalid_paths_and_nonregular_credentials_are_refused() {
    let temporary = tempfile::tempdir().unwrap();
    let path = temporary.path().join("private/connector");
    let _directory = create_private_directory(path.parent().unwrap()).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(load_or_create(&path, || unreachable!()).is_err());
    assert!(load_or_create(&path.with_file_name("bad\0name"), || unreachable!()).is_err());
}
