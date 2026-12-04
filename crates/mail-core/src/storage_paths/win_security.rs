//! Windows NTFS DACL and SID FFI helpers for protected local storage directories.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_FLAGS, ACE_HEADER, ACE_REVISION, ACL, ACL_SIZE_INFORMATION,
    AclSizeInformation, AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE, CreateWellKnownSid,
    DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetLengthSid,
    GetSecurityDescriptorControl, GetSecurityDescriptorDacl, GetTokenInformation, InitializeAcl,
    OBJECT_INHERIT_ACE, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER, TokenUser, WELL_KNOWN_SID_TYPE,
    WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::FILE_ALL_ACCESS;
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PCWSTR;

use crate::error::CoreError;

const ACL_REVISION_V2: ACE_REVISION = ACE_REVISION(2);
const ACCESS_ALLOWED_ACE_TYPE_U8: u8 = 0;

/// Verifies that `path` has a protected NTFS DACL allowing only `TOKEN_USER`, `SYSTEM`, and `Administrators`.
pub fn verify_protected_user_dacl(path: &Path) -> Result<bool, CoreError> {
    inspect_dacl_trustees(path, true, true)
}

pub(super) fn inspect_dacl_trustees(
    path: &Path,
    require_protected: bool,
    require_inherit: bool,
) -> Result<bool, CoreError> {
    const REQUIRED_INHERIT: u8 = (OBJECT_INHERIT_ACE.0 | CONTAINER_INHERIT_ACE.0) as u8;

    let user_sid = current_user_sid_bytes()?;
    let system_sid = well_known_sid_bytes(WinLocalSystemSid)?;
    let admins_sid = well_known_sid_bytes(WinBuiltinAdministratorsSid)?;

    let wide = to_wide_null(path);
    let mut p_dacl: *mut ACL = std::ptr::null_mut();
    let mut p_sd = PSECURITY_DESCRIPTOR::default();

    // SAFETY: `wide` is null-terminated; output pointers are valid stack locals.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(&mut p_dacl),
            None,
            &mut p_sd,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(CoreError::Io {
            op: "get_named_security_info",
            kind: std::io::ErrorKind::PermissionDenied,
            win32_code: Some(status.0),
        });
    }
    let _sd_guard = LocalSecurityDescriptorGuard(p_sd);

    if require_protected {
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: `p_sd` is a valid security descriptor allocated by `GetNamedSecurityInfoW`.
        unsafe { GetSecurityDescriptorControl(p_sd, &mut control, &mut revision) }.map_err(
            |err| CoreError::Io {
                op: "get_sd_control",
                kind: std::io::ErrorKind::Other,
                win32_code: Some(err.code().0 as u32),
            },
        )?;
        if (control & SE_DACL_PROTECTED.0) == 0 {
            return Ok(false);
        }
    }

    let mut dacl_present = false.into();
    let mut dacl_defaulted = false.into();
    let mut verified_dacl: *mut ACL = std::ptr::null_mut();
    // SAFETY: `p_sd` is valid until `_sd_guard` drops.
    unsafe {
        GetSecurityDescriptorDacl(
            p_sd,
            &mut dacl_present,
            &mut verified_dacl,
            &mut dacl_defaulted,
        )
    }
    .map_err(|err| CoreError::Io {
        op: "get_sd_dacl",
        kind: std::io::ErrorKind::Other,
        win32_code: Some(err.code().0 as u32),
    })?;

    if !dacl_present.as_bool() || verified_dacl.is_null() {
        return Ok(false);
    }

    let mut size_info = ACL_SIZE_INFORMATION::default();
    // SAFETY: `verified_dacl` is non-null and valid within `p_sd`.
    unsafe {
        GetAclInformation(
            verified_dacl,
            (&mut size_info as *mut ACL_SIZE_INFORMATION).cast::<c_void>(),
            std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
            AclSizeInformation,
        )
    }
    .map_err(|err| CoreError::Io {
        op: "get_acl_information",
        kind: std::io::ErrorKind::Other,
        win32_code: Some(err.code().0 as u32),
    })?;

    let mut saw_user = false;
    let mut saw_system = false;
    let mut saw_admin = false;
    for idx in 0..size_info.AceCount {
        let mut raw_ace: *mut c_void = std::ptr::null_mut();
        // SAFETY: `idx < size_info.AceCount`.
        unsafe { GetAce(verified_dacl, idx, &mut raw_ace) }.map_err(|err| CoreError::Io {
            op: "get_ace",
            kind: std::io::ErrorKind::Other,
            win32_code: Some(err.code().0 as u32),
        })?;
        // SAFETY: `raw_ace` points to a valid ACE header inside `verified_dacl`.
        let header = unsafe { &*(raw_ace.cast::<ACE_HEADER>()) };
        if header.AceType != ACCESS_ALLOWED_ACE_TYPE_U8 {
            return Ok(false);
        }
        if require_inherit && (header.AceFlags & REQUIRED_INHERIT) != REQUIRED_INHERIT {
            return Ok(false);
        }
        // SAFETY: Access-allowed ACE layout starts with `ACCESS_ALLOWED_ACE` and trailing SID bytes.
        let ace = unsafe { &*(raw_ace.cast::<ACCESS_ALLOWED_ACE>()) };
        let ace_sid = PSID((&raw const ace.SidStart).cast::<c_void>().cast_mut());
        let is_user =
            unsafe { EqualSid(ace_sid, PSID(user_sid.as_ptr().cast_mut().cast())) }.is_ok();
        let is_system =
            unsafe { EqualSid(ace_sid, PSID(system_sid.as_ptr().cast_mut().cast())) }.is_ok();
        let is_admin =
            unsafe { EqualSid(ace_sid, PSID(admins_sid.as_ptr().cast_mut().cast())) }.is_ok();

        if !(is_user || is_system || is_admin) {
            return Ok(false);
        }
        if is_user {
            saw_user = true;
        }
        if is_system {
            saw_system = true;
        }
        if is_admin {
            saw_admin = true;
        }
    }

    Ok(saw_user && saw_system && saw_admin && size_info.AceCount > 0)
}

pub(super) fn apply_protected_user_dacl(path: &Path) -> Result<(), CoreError> {
    apply_user_dacl(path, OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE)
}

pub(super) fn apply_user_dacl(path: &Path, inherit_flags: ACE_FLAGS) -> Result<(), CoreError> {
    let mut user_sid = current_user_sid_bytes()?;
    let mut system_sid = well_known_sid_bytes(WinLocalSystemSid)?;
    let mut admins_sid = well_known_sid_bytes(WinBuiltinAdministratorsSid)?;

    let sids = [
        PSID(user_sid.as_mut_ptr().cast()),
        PSID(system_sid.as_mut_ptr().cast()),
        PSID(admins_sid.as_mut_ptr().cast()),
    ];

    let total_sid_bytes: usize = sids
        .iter()
        .map(|sid| unsafe { GetLengthSid(*sid) } as usize)
        .sum();
    let ace_fixed_overhead = std::mem::size_of::<ACCESS_ALLOWED_ACE>() - std::mem::size_of::<u32>();
    let acl_byte_len =
        std::mem::size_of::<ACL>() + sids.len() * ace_fixed_overhead + total_sid_bytes;
    let acl_u32_len = acl_byte_len.div_ceil(4) + 4;
    let mut acl_buf = vec![0u32; acl_u32_len];
    let acl_ptr = acl_buf.as_mut_ptr().cast::<ACL>();

    // SAFETY: `acl_buf` is 4-byte aligned and sized cleanly for `ACL` + 3 ACEs + SIDs.
    unsafe { InitializeAcl(acl_ptr, (acl_buf.len() * 4) as u32, ACL_REVISION_V2) }.map_err(
        |err| CoreError::Io {
            op: "initialize_acl",
            kind: std::io::ErrorKind::Other,
            win32_code: Some(err.code().0 as u32),
        },
    )?;

    for sid in sids {
        // SAFETY: `acl_ptr` was initialized with sufficient capacity and `sid` is valid.
        unsafe {
            AddAccessAllowedAceEx(
                acl_ptr,
                ACL_REVISION_V2,
                inherit_flags,
                FILE_ALL_ACCESS.0,
                sid,
            )
        }
        .map_err(|err| CoreError::Io {
            op: "add_access_allowed_ace",
            kind: std::io::ErrorKind::Other,
            win32_code: Some(err.code().0 as u32),
        })?;
    }

    let wide = to_wide_null(path);
    // SAFETY: `wide` is null-terminated and `acl_ptr` lives through the call.
    let status = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl_ptr),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(CoreError::Io {
            op: "set_named_security_info",
            kind: std::io::ErrorKind::PermissionDenied,
            win32_code: Some(status.0),
        });
    }

    Ok(())
}

/// Returns the raw binary SID bytes for the current process's `TOKEN_USER`.
pub fn current_user_sid_bytes() -> Result<Vec<u8>, CoreError> {
    let mut token = HANDLE::default();
    // SAFETY: Current process pseudo-handle requires no closing; `token` receives an owned handle.
    unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.map_err(|err| {
        CoreError::Io {
            op: "open_process_token",
            kind: std::io::ErrorKind::PermissionDenied,
            win32_code: Some(err.code().0 as u32),
        }
    })?;
    let _token_guard = HandleGuard(token);

    let mut needed = 0u32;
    let first_err = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
    if first_err.is_ok() || needed == 0 {
        return Err(CoreError::Io {
            op: "get_token_user_len",
            kind: std::io::ErrorKind::Other,
            win32_code: first_err.err().map(|e| e.code().0 as u32),
        });
    }

    // Allocate 8-byte aligned storage so `TOKEN_USER` pointer fields satisfy alignment.
    let mut buf = vec![0u64; (needed as usize).div_ceil(std::mem::size_of::<u64>())];
    // SAFETY: `buf` provides at least `needed` bytes and 8-byte alignment for `TOKEN_USER`.
    unsafe {
        GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )
    }
    .map_err(|err| CoreError::Io {
        op: "get_token_user",
        kind: std::io::ErrorKind::PermissionDenied,
        win32_code: Some(err.code().0 as u32),
    })?;

    // SAFETY: `buf` holds a `TOKEN_USER` struct whose `User.Sid` points inside `buf`.
    let token_user = unsafe { &*(buf.as_ptr().cast::<TOKEN_USER>()) };
    let sid_ptr = token_user.User.Sid;
    let sid_len = unsafe { GetLengthSid(sid_ptr) } as usize;
    let sid_slice = unsafe { std::slice::from_raw_parts(sid_ptr.0.cast::<u8>(), sid_len) };
    Ok(sid_slice.to_vec())
}

fn well_known_sid_bytes(sid_type: WELL_KNOWN_SID_TYPE) -> Result<Vec<u8>, CoreError> {
    let mut sid_size = 68u32;
    let mut buf = vec![0u8; sid_size as usize];
    // SAFETY: `buf` is sized to `SECURITY_MAX_SID_SIZE` (68 bytes).
    unsafe {
        CreateWellKnownSid(
            sid_type,
            None,
            Some(PSID(buf.as_mut_ptr().cast())),
            &mut sid_size,
        )
    }
    .map_err(|err| CoreError::Io {
        op: "create_well_known_sid",
        kind: std::io::ErrorKind::Other,
        win32_code: Some(err.code().0 as u32),
    })?;
    buf.truncate(sid_size as usize);
    Ok(buf)
}

fn to_wide_null(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            // SAFETY: Owned Win32 handle obtained from `OpenProcessToken`.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct LocalSecurityDescriptorGuard(PSECURITY_DESCRIPTOR);

impl Drop for LocalSecurityDescriptorGuard {
    fn drop(&mut self) {
        if !self.0.0.is_null() {
            // SAFETY: Allocated by `GetNamedSecurityInfoW`.
            let _ = unsafe { LocalFree(Some(HLOCAL(self.0.0))) };
        }
    }
}
