//! Windows credential-store internals. Only the parent module opens protected
//! directories/files; native allocation, handle and DACL details stay here.

use std::ffi::c_void;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation as foundation;
use windows_sys::Win32::Security as security;
use windows_sys::Win32::Security::Authorization as authorization;
use windows_sys::Win32::Storage::FileSystem as filesystem;
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

struct LocalAllocation(*mut c_void);

impl Drop for LocalAllocation {
    fn drop(&mut self) {
        // Both SDDL conversions and GetSecurityInfo allocate with LocalAlloc.
        unsafe { foundation::LocalFree(self.0) };
    }
}

struct PrivatePermissions {
    descriptor: LocalAllocation,
}

impl PrivatePermissions {
    fn current_user() -> io::Result<Self> {
        let sid = current_user_sid_text()?;
        // Use the token SID, never localized account/group names. Explicit ownership
        // also works when an elevated token's default owner is Administrators.
        Self::from_sddl(&format!("O:{sid}D:P(A;OICI;FA;;;{sid})"))
    }

    fn from_sddl(sddl: &str) -> io::Result<Self> {
        let text: Vec<u16> = sddl.encode_utf16().chain(Some(0)).collect();
        let mut descriptor = null_mut();
        win32_result(unsafe {
            authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW(
                text.as_ptr(),
                1,
                &mut descriptor,
                null_mut(),
            )
        })?;
        Ok(Self {
            descriptor: LocalAllocation(descriptor),
        })
    }

    fn attributes(&self) -> security::SECURITY_ATTRIBUTES {
        security::SECURITY_ATTRIBUTES {
            nLength: size_of::<security::SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.0,
            bInheritHandle: 0,
        }
    }

    fn verify(&self, file: &File) -> io::Result<()> {
        let descriptor = file_security_descriptor(file)?;
        self.verify_descriptor(descriptor.0)
    }

    fn verify_descriptor(&self, descriptor: security::PSECURITY_DESCRIPTOR) -> io::Result<()> {
        let mut control = 0;
        let mut revision = 0;
        win32_result(unsafe {
            security::GetSecurityDescriptorControl(descriptor, &mut control, &mut revision)
        })?;
        let owner = descriptor_owner(descriptor)?;
        let expected_owner = descriptor_owner(self.descriptor.0)?;
        if control & security::SE_DACL_PROTECTED == 0
            || unsafe { security::EqualSid(owner, expected_owner) } == 0
        {
            return Err(private_acl_error());
        }
        verify_owner_only_acl(descriptor, expected_owner)
    }
}

fn current_user_sid_text() -> io::Result<String> {
    let token_user = current_token_user()?;
    // The Vec is word-aligned and remains alive while TOKEN_USER's SID is used.
    let sid = unsafe {
        (*token_user.as_ptr().cast::<security::TOKEN_USER>())
            .User
            .Sid
    };
    let mut text = null_mut();
    win32_result(unsafe { authorization::ConvertSidToStringSidW(sid, &mut text) })?;
    // The conversion transfers ownership of a NUL-terminated LocalAlloc string.
    unsafe { take_local_utf16(text) }
}

unsafe fn take_local_utf16(text: *mut u16) -> io::Result<String> {
    let allocation = LocalAllocation(text.cast());
    let mut length = 0;
    while unsafe { *text.add(length) } != 0 {
        length += 1;
    }
    let units = unsafe { std::slice::from_raw_parts(allocation.0.cast::<u16>(), length) };
    String::from_utf16(units).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn file_security_descriptor(file: &File) -> io::Result<LocalAllocation> {
    let mut descriptor = null_mut();
    let status = unsafe {
        authorization::GetSecurityInfo(
            file.as_raw_handle(),
            authorization::SE_FILE_OBJECT,
            security::OWNER_SECURITY_INFORMATION | security::DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    Ok(LocalAllocation(descriptor))
}

fn current_token_user() -> io::Result<Vec<usize>> {
    let token = process_token()?;
    let mut required = token_user_size(&token)?;
    let mut token_user = vec![0usize; (required as usize).div_ceil(size_of::<usize>())];
    win32_result(unsafe {
        security::GetTokenInformation(
            token.as_raw_handle(),
            security::TokenUser,
            token_user.as_mut_ptr().cast(),
            required,
            &mut required,
        )
    })?;
    Ok(token_user)
}

fn process_token() -> io::Result<OwnedHandle> {
    let mut raw_token = null_mut();
    win32_result(unsafe {
        OpenProcessToken(GetCurrentProcess(), security::TOKEN_QUERY, &mut raw_token)
    })?;
    Ok(unsafe { OwnedHandle::from_raw_handle(raw_token) })
}

fn token_user_size(token: &OwnedHandle) -> io::Result<u32> {
    let mut required = 0;
    unsafe {
        security::GetTokenInformation(
            token.as_raw_handle(),
            security::TokenUser,
            null_mut(),
            0,
            &mut required,
        )
    };
    if required < size_of::<security::TOKEN_USER>() as u32 {
        return Err(io::Error::last_os_error());
    }
    Ok(required)
}

fn descriptor_owner(descriptor: security::PSECURITY_DESCRIPTOR) -> io::Result<security::PSID> {
    let mut owner = null_mut();
    let mut defaulted = 0;
    win32_result(unsafe {
        security::GetSecurityDescriptorOwner(descriptor, &mut owner, &mut defaulted)
    })?;
    if owner.is_null() {
        return Err(private_acl_error());
    }
    Ok(owner)
}

fn verify_owner_only_acl(
    descriptor: security::PSECURITY_DESCRIPTOR,
    owner: security::PSID,
) -> io::Result<()> {
    let acl = descriptor_dacl(descriptor)?;
    if unsafe { (*acl).AceCount } != 1 {
        return Err(private_acl_error());
    }
    let mut raw_ace = null_mut();
    win32_result(unsafe { security::GetAce(acl, 0, &mut raw_ace) })?;
    verify_owner_allow_ace(raw_ace, owner)
}

fn descriptor_dacl(descriptor: security::PSECURITY_DESCRIPTOR) -> io::Result<*mut security::ACL> {
    let mut present = 0;
    let mut defaulted = 0;
    let mut acl = null_mut();
    win32_result(unsafe {
        security::GetSecurityDescriptorDacl(descriptor, &mut present, &mut acl, &mut defaulted)
    })?;
    if present == 0 || acl.is_null() {
        return Err(private_acl_error());
    }
    Ok(acl)
}

fn verify_owner_allow_ace(raw_ace: *const c_void, owner: security::PSID) -> io::Result<()> {
    let header = unsafe { &*raw_ace.cast::<security::ACE_HEADER>() };
    // ACCESS_ALLOWED_ACE_TYPE = 0; reject deny, callback, object and inherit-only ACEs.
    if header.AceType != 0
        || header.AceSize < size_of::<security::ACCESS_ALLOWED_ACE>() as u16
        || header.AceFlags & security::INHERIT_ONLY_ACE as u8 != 0
    {
        return Err(private_acl_error());
    }
    let ace = unsafe { &*raw_ace.cast::<security::ACCESS_ALLOWED_ACE>() };
    let sid = std::ptr::addr_of!(ace.SidStart).cast_mut().cast();
    if ace.Mask != filesystem::FILE_ALL_ACCESS || unsafe { security::EqualSid(sid, owner) } == 0 {
        return Err(private_acl_error());
    }
    Ok(())
}

fn private_acl_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "expected current-user ownership and a protected DACL granting only that user full access",
    )
}

fn win32_result(success: i32) -> io::Result<()> {
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wide_path(path: &Path) -> io::Result<Vec<u16>> {
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    if units.contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a path without NUL",
        ));
    }
    Ok(units.into_iter().chain(Some(0)).collect())
}

fn create_directory_tree(path: &Path, permissions: &PrivatePermissions) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty() && !parent.exists())
    {
        create_directory_tree(parent, permissions)?;
    }
    create_directory_entry(path, permissions)
}

fn create_directory_entry(path: &Path, permissions: &PrivatePermissions) -> io::Result<()> {
    let path = wide_path(path)?;
    let result = win32_result(unsafe {
        filesystem::CreateDirectoryW(path.as_ptr(), &permissions.attributes())
    });
    match result {
        Err(error) if error.raw_os_error() == Some(foundation::ERROR_ALREADY_EXISTS as i32) => {
            Ok(())
        }
        other => other,
    }
}

fn open_protected_handle(
    path: &Path,
    permissions: &PrivatePermissions,
    directory: bool,
) -> io::Result<File> {
    let (access, disposition) = if directory {
        (
            filesystem::READ_CONTROL | filesystem::FILE_READ_ATTRIBUTES,
            filesystem::OPEN_EXISTING,
        )
    } else {
        (
            foundation::GENERIC_READ | foundation::GENERIC_WRITE,
            filesystem::OPEN_ALWAYS,
        )
    };
    let file = open_native_file(path, permissions, access, disposition)?;
    verify_regular_handle(&file, directory)?;
    permissions.verify(&file)?;
    Ok(file)
}

fn open_native_file(
    path: &Path,
    permissions: &PrivatePermissions,
    access: u32,
    disposition: u32,
) -> io::Result<File> {
    let path = wide_path(path)?;
    let flags = filesystem::FILE_FLAG_OPEN_REPARSE_POINT
        | filesystem::FILE_FLAG_BACKUP_SEMANTICS
        | filesystem::SECURITY_SQOS_PRESENT
        | filesystem::SECURITY_IDENTIFICATION;
    let handle = unsafe {
        filesystem::CreateFileW(
            path.as_ptr(),
            access,
            filesystem::FILE_SHARE_READ | filesystem::FILE_SHARE_WRITE,
            &permissions.attributes(),
            disposition,
            flags,
            null_mut(),
        )
    };
    if handle == foundation::INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn verify_regular_handle(file: &File, directory: bool) -> io::Result<()> {
    let metadata = file.metadata()?;
    if metadata.file_attributes() & filesystem::FILE_ATTRIBUTE_REPARSE_POINT != 0
        || (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a regular private file/directory without a reparse point",
        ));
    }
    Ok(())
}

/// Creates a private tree and holds its leaf against replacement during setup.
/// Example: `let directory = create_private_directory(parent)?;`.
pub(super) fn create_private_directory(path: &Path) -> Result<File, String> {
    let operation = || {
        let permissions = PrivatePermissions::current_user()?;
        create_directory_tree(path, &permissions)?;
        open_protected_handle(path, &permissions, true)
    };
    operation().map_err(|error| {
        format!("credential directory {path:?}; expected private directory: {error}")
    })
}

/// Opens or creates a credential with its DACL already private, before any write.
/// Example: `let file = open_private_file(path)?; file.lock()?;`.
pub(super) fn open_private_file(path: &Path) -> Result<File, String> {
    let operation = || {
        let permissions = PrivatePermissions::current_user()?;
        open_protected_handle(path, &permissions, false)
    };
    operation().map_err(|error| {
        format!("credential file {path:?}; expected private regular file: {error}")
    })
}

#[cfg(test)]
mod tests;
