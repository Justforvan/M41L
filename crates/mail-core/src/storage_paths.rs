//! Local storage path management, user-only NTFS DACLs, and safe temp cleanup.

use std::ffi::c_void;
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SE_FILE_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACE_REVISION, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
    AddAccessAllowedAceEx, CONTAINER_INHERIT_ACE, CreateWellKnownSid, DACL_SECURITY_INFORMATION,
    EqualSid, GetAce, GetAclInformation, GetLengthSid, GetSecurityDescriptorControl,
    GetSecurityDescriptorDacl, GetTokenInformation, InitializeAcl, OBJECT_INHERIT_ACE,
    PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WELL_KNOWN_SID_TYPE, WinBuiltinAdministratorsSid,
    WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PCWSTR;

use crate::error::CoreError;

const APP_DIR_NAME: &str = "m41-mail";
const ACL_REVISION_V2: ACE_REVISION = ACE_REVISION(2);
const ACCESS_ALLOWED_ACE_TYPE_U8: u8 = 0;

/// Resolved directory layout for local M41L state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppPaths {
    root: PathBuf,
}

/// Summary of `tmp/` cleanup behavior during startup or shutdown.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct PurgeReport {
    pub removed_files: usize,
    pub removed_dirs: usize,
    pub skipped_locked: usize,
    pub skipped_reparse_points: usize,
}

impl AppPaths {
    /// Resolves the production data directory `%LOCALAPPDATA%\m41-mail\`.
    pub fn resolve_default() -> Result<Self, CoreError> {
        let base_dirs = directories::BaseDirs::new().ok_or(CoreError::Runtime {
            op: "resolve_base_dirs",
            reason: "local appdata directory unavailable",
        })?;
        Ok(Self {
            root: base_dirs.data_local_dir().join(APP_DIR_NAME),
        })
    }

    /// Creates an `AppPaths` rooted at an explicit directory (used in tests).
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn db_path(&self) -> PathBuf {
        self.root.join("m41.db")
    }

    pub fn db_backup_path(&self) -> PathBuf {
        self.root.join("m41.db.bak")
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    pub fn draft_blobs_dir(&self) -> PathBuf {
        self.root.join("draft_blobs")
    }

    pub fn outbox_blobs_dir(&self) -> PathBuf {
        self.root.join("outbox_blobs")
    }

    pub fn tmp_dir(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }

    /// Ensures the root and `logs/` directories exist with user-only NTFS DACLs.
    pub fn ensure_log_dir(&self) -> Result<(), CoreError> {
        ensure_protected_dir(&self.root)?;
        ensure_protected_dir(&self.logs_dir())?;
        Ok(())
    }

    /// Ensures all persistent and transient M41L directories exist with protected NTFS DACLs.
    pub fn ensure_protected_dirs(&self) -> Result<(), CoreError> {
        ensure_protected_dir(&self.root)?;
        for dir in [
            self.blobs_dir(),
            self.draft_blobs_dir(),
            self.outbox_blobs_dir(),
            self.tmp_dir(),
            self.logs_dir(),
        ] {
            ensure_protected_dir(&dir)?;
        }
        Ok(())
    }

    /// Purges non-locked entries inside `tmp/` without following junction reparse points.
    pub fn purge_tmp_dir(&self) -> Result<PurgeReport, CoreError> {
        let tmp = self.tmp_dir();
        match fs::symlink_metadata(&tmp) {
            Ok(meta) => {
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    return Err(CoreError::PathRejected {
                        op: "purge_tmp_dir",
                        reason: "reparse_point",
                    });
                }
                if !meta.is_dir() {
                    return Err(CoreError::PathRejected {
                        op: "purge_tmp_dir",
                        reason: "not_a_directory",
                    });
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(PurgeReport::default());
            }
            Err(err) => return Err(CoreError::from_io("symlink_metadata", &err)),
        }
        let mut report = PurgeReport::default();
        purge_dir_contents(&tmp, &mut report)?;
        Ok(report)
    }
}

/// Ensures `dir` exists, is a real directory (not a file or reparse point), and enforces a user-only NTFS DACL.
pub fn ensure_protected_dir(dir: &Path) -> Result<(), CoreError> {
    validate_dir_candidate(dir)?;
    if !exists_no_follow(dir)? {
        fs::create_dir_all(dir).map_err(|err| CoreError::from_io("create_dir_all", &err))?;
    }
    validate_dir_candidate(dir)?;
    apply_protected_user_dacl(dir)
}

fn validate_dir_candidate(dir: &Path) -> Result<(), CoreError> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                return Err(CoreError::PathRejected {
                    op: "ensure_protected_dir",
                    reason: "reparse_point",
                });
            }
            if !meta.is_dir() {
                return Err(CoreError::PathRejected {
                    op: "ensure_protected_dir",
                    reason: "not_a_directory",
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CoreError::from_io("symlink_metadata", &err)),
    }
}

/// Returns `true` when `path` exists as a Windows reparse point (junction or symlink).
pub fn is_reparse_point(path: &Path) -> Result<bool, CoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok((meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::from_io("symlink_metadata", &err)),
    }
}

fn exists_no_follow(path: &Path) -> Result<bool, CoreError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(CoreError::from_io("symlink_metadata", &err)),
    }
}

fn purge_dir_contents(dir: &Path, report: &mut PurgeReport) -> Result<(), CoreError> {
    let entries = fs::read_dir(dir).map_err(|err| CoreError::from_io("read_dir_tmp", &err))?;
    for entry_res in entries {
        let entry = entry_res.map_err(|err| CoreError::from_io("read_dir_entry", &err))?;
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(CoreError::from_io("tmp_entry_metadata", &err)),
        };

        // Never follow or mutate targets behind junctions or symlinks.
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            report.skipped_reparse_points += 1;
            continue;
        }

        if meta.is_dir() {
            purge_dir_contents(&path, report)?;
            match fs::remove_dir(&path) {
                Ok(()) => report.removed_dirs += 1,
                Err(err) if is_benign_tmp_cleanup_err(&err) => {}
                Err(err) => return Err(CoreError::from_io("remove_tmp_dir", &err)),
            }
        } else {
            match fs::remove_file(&path) {
                Ok(()) => report.removed_files += 1,
                Err(err) if is_locked_or_access_err(&err) => {
                    report.skipped_locked += 1;
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(CoreError::from_io("remove_tmp_file", &err)),
            }
        }
    }
    Ok(())
}

fn is_locked_or_access_err(err: &std::io::Error) -> bool {
    // Win32 5=ACCESS_DENIED (delete-pending or read-only), 32=SHARING_VIOLATION, 33=LOCK_VIOLATION, 1224=USER_MAPPED_FILE.
    matches!(err.raw_os_error(), Some(5 | 32 | 33 | 1224))
}

fn is_benign_tmp_cleanup_err(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::DirectoryNotEmpty
        || err.kind() == std::io::ErrorKind::NotFound
        || is_locked_or_access_err(err)
        || err.raw_os_error() == Some(145)
}

/// Verifies that `path` has a protected NTFS DACL allowing only `TOKEN_USER`, `SYSTEM`, and `Administrators`.
pub fn verify_protected_user_dacl(path: &Path) -> Result<bool, CoreError> {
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

    let mut control = 0u16;
    let mut revision = 0u32;
    // SAFETY: `p_sd` is a valid security descriptor allocated by `GetNamedSecurityInfoW`.
    unsafe { GetSecurityDescriptorControl(p_sd, &mut control, &mut revision) }.map_err(|err| {
        CoreError::Io {
            op: "get_sd_control",
            kind: std::io::ErrorKind::Other,
            win32_code: Some(err.code().0 as u32),
        }
    })?;
    if (control & SE_DACL_PROTECTED.0) == 0 {
        return Ok(false);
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
        // SAFETY: Access-allowed ACE layout starts with `ACCESS_ALLOWED_ACE` and trailing SID bytes.
        let ace = unsafe { &*(raw_ace.cast::<ACCESS_ALLOWED_ACE>()) };
        let ace_sid = PSID((&raw const ace.SidStart).cast::<c_void>().cast_mut());
        let is_user = unsafe { EqualSid(ace_sid, PSID(user_sid.as_ptr().cast_mut().cast())) }.is_ok();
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
    }

    Ok(saw_user && size_info.AceCount > 0)
}

fn apply_protected_user_dacl(path: &Path) -> Result<(), CoreError> {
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
    let acl_byte_len = std::mem::size_of::<ACL>() + sids.len() * ace_fixed_overhead + total_sid_bytes;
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

    let inherit_flags = OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE;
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

#[cfg(test)]
mod tests {
    use std::fs::{File, OpenOptions};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::fs::OpenOptionsExt;
    use std::process::Command;

    use super::{AppPaths, is_reparse_point, verify_protected_user_dacl};

    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "m41l-test-{label}-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn create_junction(link: &std::path::Path, target: &std::path::Path) {
        let output = Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(link)
            .arg(target)
            .output()
            .expect("invoke mklink /J");
        assert!(output.status.success(), "mklink /J failed");
    }

    #[test]
    fn protected_ntfs_dacl_restricts_trustees_to_user_system_and_admins() {
        let root = unique_temp_dir("dacl");
        let paths = AppPaths::from_root(root.join("m41-mail"));
        paths.ensure_protected_dirs().expect("ensure protected dirs");

        for dir in [
            paths.root(),
            &paths.blobs_dir(),
            &paths.draft_blobs_dir(),
            &paths.outbox_blobs_dir(),
            &paths.tmp_dir(),
            &paths.logs_dir(),
        ] {
            assert!(
                verify_protected_user_dacl(dir).expect("verify DACL"),
                "protected DACL check failed for {}",
                dir.display()
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn purge_tmp_dir_handles_locked_files_and_skips_junctions() {
        let root = unique_temp_dir("tmp-purge");
        let paths = AppPaths::from_root(root.join("m41-mail"));
        paths.ensure_protected_dirs().expect("ensure dirs");

        let removable = paths.tmp_dir().join("stale.html");
        std::fs::write(&removable, b"stale").expect("write stale file");

        // Keep an exclusive lock on one file to simulate an open browser/viewer handle.
        let locked_path = paths.tmp_dir().join("locked.pdf");
        let locked_handle = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .share_mode(0)
            .open(&locked_path)
            .expect("open exclusively locked file");

        let external_target = root.join("external-target");
        std::fs::create_dir_all(&external_target).expect("create external target");
        let preserved = external_target.join("keep.txt");
        std::fs::write(&preserved, b"must survive").expect("write external file");

        let child_junction = paths.tmp_dir().join("escape");
        create_junction(&child_junction, &external_target);
        assert!(is_reparse_point(&child_junction).expect("check junction"));

        let report = paths.purge_tmp_dir().expect("purge tmp");
        assert_eq!(report.removed_files, 1);
        assert_eq!(report.skipped_locked, 1);
        assert_eq!(report.skipped_reparse_points, 1);
        assert!(!removable.exists());
        assert!(locked_path.exists());
        assert!(preserved.exists(), "junction target file must remain intact");

        drop(locked_handle);
        let _ = std::fs::remove_dir(&child_junction);
        let _ = File::open(&locked_path);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn purge_tmp_dir_rejects_when_tmp_root_is_junction() {
        let root = unique_temp_dir("tmp-root-junction");
        let app_root = root.join("m41-mail");
        let paths = AppPaths::from_root(&app_root);
        std::fs::create_dir_all(&app_root).expect("create app root");

        let external = root.join("outside");
        std::fs::create_dir_all(&external).expect("create outside");
        std::fs::write(external.join("do-not-delete.txt"), b"x").expect("write outside file");

        create_junction(&paths.tmp_dir(), &external);
        let err = paths
            .purge_tmp_dir()
            .expect_err("junction tmp root must be rejected");
        assert!(err.to_string().contains("reparse_point"));
        assert!(external.join("do-not-delete.txt").exists());

        let _ = std::fs::remove_dir(paths.tmp_dir());
        let _ = std::fs::remove_dir_all(&root);
        let _ = external.as_os_str().encode_wide().count();
    }

    #[test]
    fn ensure_protected_dirs_rejects_junctions_and_regular_files() {
        let root = unique_temp_dir("ensure-guards");
        let target = root.join("real-target");
        std::fs::create_dir_all(&target).expect("create target");

        let junction_root = root.join("junction-app");
        create_junction(&junction_root, &target);
        let junction_paths = AppPaths::from_root(&junction_root);
        let err = junction_paths
            .ensure_log_dir()
            .expect_err("junction root must be rejected");
        assert!(err.to_string().contains("reparse_point"));
        let _ = std::fs::remove_dir(&junction_root);

        let file_app = root.join("file-app");
        let file_paths = AppPaths::from_root(&file_app);
        std::fs::create_dir_all(&file_app).expect("create file_app");
        std::fs::write(file_paths.logs_dir(), b"not-a-dir").expect("create regular file at logs");
        let file_err = file_paths
            .ensure_protected_dirs()
            .expect_err("regular file at protected dir path must be rejected");
        assert!(file_err.to_string().contains("not_a_directory"));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn purge_tmp_dir_handles_nested_subdirectories() {
        let root = unique_temp_dir("tmp-nested");
        let paths = AppPaths::from_root(root.join("m41-mail"));
        paths.ensure_protected_dirs().expect("ensure dirs");

        let clean_sub = paths.tmp_dir().join("clean_sub");
        std::fs::create_dir_all(&clean_sub).expect("create clean sub");
        std::fs::write(clean_sub.join("a.html"), b"a").expect("write nested file");

        let busy_sub = paths.tmp_dir().join("busy_sub");
        std::fs::create_dir_all(&busy_sub).expect("create busy sub");
        let locked_nested = busy_sub.join("open.pdf");
        let locked_handle = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .share_mode(0)
            .open(&locked_nested)
            .expect("open nested locked file");

        let report = paths.purge_tmp_dir().expect("purge nested tmp");
        assert_eq!(report.removed_files, 1);
        assert_eq!(report.removed_dirs, 1);
        assert_eq!(report.skipped_locked, 1);
        assert!(!clean_sub.exists());
        assert!(busy_sub.exists());
        assert!(locked_nested.exists());

        drop(locked_handle);
        let _ = File::open(&locked_nested);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn purge_tmp_dir_rejects_regular_file_and_skips_access_denied_entries() {
        let file_root = unique_temp_dir("tmp-file-err");
        let file_paths = AppPaths::from_root(file_root.join("m41-mail"));
        std::fs::create_dir_all(file_paths.root()).expect("create root");
        std::fs::write(file_paths.tmp_dir(), b"not-a-dir").expect("write regular tmp file");
        let err = file_paths
            .purge_tmp_dir()
            .expect_err("regular file at tmp/ must return PathRejected");
        assert!(err.to_string().contains("not_a_directory"));
        let _ = std::fs::remove_dir_all(&file_root);

        let root = unique_temp_dir("tmp-access-denied");
        let paths = AppPaths::from_root(root.join("m41-mail"));
        paths.ensure_protected_dirs().expect("ensure dirs");

        // Mark a FILE_SHARE_DELETE file delete-pending via SetFileInformationByHandle(FileDispositionInfo)
        // so the directory entry remains until the handle closes and deletion returns ERROR_ACCESS_DENIED (5).
        let delete_pending = paths.tmp_dir().join("delete-pending.html");
        let held_delete_handle = OpenOptions::new()
            .create(true)
            .write(true)
            .read(true)
            .access_mode(0xC001_0000) // GENERIC_READ | GENERIC_WRITE | DELETE
            .share_mode(1 | 2 | 4)
            .open(&delete_pending)
            .expect("open FILE_SHARE_DELETE handle");
        {
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::Storage::FileSystem::{
                FILE_DISPOSITION_INFO, FileDispositionInfo, SetFileInformationByHandle,
            };
            let info = FILE_DISPOSITION_INFO {
                DeleteFile: true.into(),
            };
            // SAFETY: `held_delete_handle` is valid and `info` matches `FileDispositionInfo`.
            unsafe {
                SetFileInformationByHandle(
                    windows::Win32::Foundation::HANDLE(held_delete_handle.as_raw_handle()),
                    FileDispositionInfo,
                    (&raw const info).cast(),
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
            }
            .expect("mark delete-pending via FileDispositionInfo");
        }

        let report = paths.purge_tmp_dir().expect("purge skips access-denied entries");
        assert_eq!(report.skipped_locked, 1);

        drop(held_delete_handle);
        let _ = std::fs::remove_dir_all(&root);
    }
}
