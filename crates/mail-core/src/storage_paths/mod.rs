//! Local storage path management, user-only NTFS DACLs, and safe temp cleanup.

use std::collections::HashSet;
use std::ffi::c_void;
use std::fs;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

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
use windows::Win32::Storage::FileSystem::{FILE_ALL_ACCESS, FILE_ATTRIBUTE_REPARSE_POINT};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::PCWSTR;

use crate::domain::{AccountId, MessageId};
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

    /// Returns the three per-account blob directories under `blobs/`, `draft_blobs/`, and `outbox_blobs/`.
    pub fn account_blob_dirs(&self, account_id: &AccountId) -> [PathBuf; 3] {
        let id = account_id.as_str();
        [
            self.blobs_dir().join(id),
            self.draft_blobs_dir().join(id),
            self.outbox_blobs_dir().join(id),
        ]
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
        if check_non_reparse_dir(&self.root, "purge_tmp_dir")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let tmp = self.tmp_dir();
        if check_non_reparse_dir(&tmp, "purge_tmp_dir")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let mut report = PurgeReport::default();
        purge_dir_contents(&tmp, &mut report)?;
        Ok(report)
    }

    /// Returns the canonical path for an inline or cached blob:
    /// `blobs/<account_id>/<message_id>/<blob_uuid>.bin`.
    pub fn blob_path(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        blob_uuid: &str,
    ) -> PathBuf {
        self.blobs_dir()
            .join(account_id.as_str())
            .join(message_id.as_str())
            .join(format!("{blob_uuid}.bin"))
    }

    /// Copy-Commit-Sweep atomic blob write:
    /// writes `<blob_uuid>.part`, flushes, calls `sync_all`, and atomically renames to
    /// `blobs/<account_id>/<message_id>/<blob_uuid>.bin` while rejecting NTFS reparse points.
    pub fn write_blob_atomic(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        blob_uuid: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, CoreError> {
        if blob_uuid.is_empty()
            || blob_uuid.contains(['/', '\\', '.', '\0'])
            || blob_uuid.chars().any(char::is_control)
        {
            return Err(CoreError::PathRejected {
                op: "write_blob_atomic",
                reason: "invalid_blob_uuid",
            });
        }

        let blobs_root = self.blobs_dir();
        let account_dir = blobs_root.join(account_id.as_str());
        let message_dir = account_dir.join(message_id.as_str());

        for dir in [self.root.as_path(), blobs_root.as_path(), account_dir.as_path(), message_dir.as_path()] {
            if check_non_reparse_dir(dir, "write_blob_atomic")?.is_none() {
                fs::create_dir_all(dir)
                    .map_err(|err| CoreError::from_io("write_blob_atomic_mkdir", &err))?;
                check_non_reparse_dir(dir, "write_blob_atomic")?;
            }
        }

        let part_path = message_dir.join(format!("{blob_uuid}.part"));
        let final_path = message_dir.join(format!("{blob_uuid}.bin"));

        let write_outcome = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&part_path)?;
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_outcome {
            let _ = fs::remove_file(&part_path);
            return Err(CoreError::from_io("write_blob_atomic", &err));
        }

        if let Err(err) = fs::rename(&part_path, &final_path) {
            let _ = fs::remove_file(&part_path);
            return Err(CoreError::from_io("write_blob_atomic_rename", &err));
        }

        Ok(final_path)
    }

    /// Startup orphan-blob garbage collector for `blobs/<account_id>/<message_id>/<blob_uuid>.bin`.
    ///
    /// Removes unreferenced `.bin` files, leftover `.part` files, and empty directories without
    /// following NTFS reparse points.
    pub fn gc_orphan_blobs(
        &self,
        referenced_blobs: &HashSet<(String, String, String)>,
    ) -> Result<PurgeReport, CoreError> {
        let mut report = PurgeReport::default();
        if check_non_reparse_dir(&self.root, "gc_orphan_blobs")?.is_none() {
            return Ok(report);
        }
        let blobs_root = self.blobs_dir();
        if check_non_reparse_dir(&blobs_root, "gc_orphan_blobs")?.is_none() {
            return Ok(report);
        }

        let account_entries = match fs::read_dir(&blobs_root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(err) => return Err(CoreError::from_io("gc_orphan_blobs_read_dir", &err)),
        };

        for acct_res in account_entries {
            let acct_entry =
                acct_res.map_err(|err| CoreError::from_io("gc_orphan_blobs_entry", &err))?;
            let acct_path = acct_entry.path();
            let acct_meta = match fs::symlink_metadata(&acct_path) {
                Ok(m) => m,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(CoreError::from_io("gc_orphan_blobs_meta", &err)),
            };
            if (acct_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                report.skipped_reparse_points += 1;
                continue;
            }
            if !acct_meta.is_dir() {
                if remove_file_clearing_readonly(&acct_path, &acct_meta).is_ok() {
                    report.removed_files += 1;
                }
                continue;
            }
            let acct_name = acct_entry.file_name().to_string_lossy().into_owned();

            let msg_entries = match fs::read_dir(&acct_path) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) if is_locked_or_access_err(&err) => {
                    report.skipped_locked += 1;
                    continue;
                }
                Err(err) => return Err(CoreError::from_io("gc_orphan_blobs_read_acct", &err)),
            };

            for msg_res in msg_entries {
                let msg_entry =
                    msg_res.map_err(|err| CoreError::from_io("gc_orphan_blobs_msg_entry", &err))?;
                let msg_path = msg_entry.path();
                let msg_meta = match fs::symlink_metadata(&msg_path) {
                    Ok(m) => m,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => return Err(CoreError::from_io("gc_orphan_blobs_msg_meta", &err)),
                };
                if (msg_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    report.skipped_reparse_points += 1;
                    continue;
                }
                if !msg_meta.is_dir() {
                    if remove_file_clearing_readonly(&msg_path, &msg_meta).is_ok() {
                        report.removed_files += 1;
                    }
                    continue;
                }
                let msg_name = msg_entry.file_name().to_string_lossy().into_owned();

                let file_entries = match fs::read_dir(&msg_path) {
                    Ok(entries) => entries,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) if is_locked_or_access_err(&err) => {
                        report.skipped_locked += 1;
                        continue;
                    }
                    Err(err) => return Err(CoreError::from_io("gc_orphan_blobs_read_msg", &err)),
                };

                for file_res in file_entries {
                    let file_entry = file_res
                        .map_err(|err| CoreError::from_io("gc_orphan_blobs_file_entry", &err))?;
                    let file_path = file_entry.path();
                    let file_meta = match fs::symlink_metadata(&file_path) {
                        Ok(m) => m,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(err) => {
                            return Err(CoreError::from_io("gc_orphan_blobs_file_meta", &err));
                        }
                    };
                    if (file_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                        report.skipped_reparse_points += 1;
                        continue;
                    }
                    if file_meta.is_dir() {
                        purge_dir_contents(&file_path, &mut report)?;
                        if remove_dir_clearing_readonly(&file_path, &file_meta).is_ok() {
                            report.removed_dirs += 1;
                        }
                        continue;
                    }

                    let file_name = file_entry.file_name().to_string_lossy().into_owned();
                    let keep = file_name.strip_suffix(".bin").is_some_and(|uuid| {
                        referenced_blobs.contains(&(
                            acct_name.clone(),
                            msg_name.clone(),
                            uuid.to_owned(),
                        ))
                    });
                    if !keep {
                        match remove_file_clearing_readonly(&file_path, &file_meta) {
                            Ok(()) => report.removed_files += 1,
                            Err(err) if is_locked_or_access_err(&err) => report.skipped_locked += 1,
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => {
                                return Err(CoreError::from_io("gc_orphan_blobs_remove", &err));
                            }
                        }
                    }
                }

                match remove_dir_clearing_readonly(&msg_path, &msg_meta) {
                    Ok(()) => report.removed_dirs += 1,
                    Err(err) if is_benign_tmp_cleanup_err(&err) => {}
                    Err(err) => return Err(CoreError::from_io("gc_orphan_blobs_rmdir_msg", &err)),
                }
            }

            match remove_dir_clearing_readonly(&acct_path, &acct_meta) {
                Ok(()) => report.removed_dirs += 1,
                Err(err) if is_benign_tmp_cleanup_err(&err) => {}
                Err(err) => return Err(CoreError::from_io("gc_orphan_blobs_rmdir_acct", &err)),
            }
        }

        Ok(report)
    }

    /// Purges `{blobs,draft_blobs,outbox_blobs}/<account_id>/` without following NTFS reparse points.
    ///
    /// Missing directories succeed as clean no-ops, locked files are skipped without aborting,
    /// and a reparse point at one bucket rejects with `CoreError::PathRejected` after still
    /// purging all real sibling blob directories.
    pub fn purge_account_blobs(&self, account_id: &AccountId) -> Result<PurgeReport, CoreError> {
        if check_non_reparse_dir(&self.root, "purge_account_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }

        let mut report = PurgeReport::default();
        let mut first_err: Option<CoreError> = None;

        for parent in [self.blobs_dir(), self.draft_blobs_dir(), self.outbox_blobs_dir()] {
            match check_non_reparse_dir(&parent, "purge_account_blobs") {
                Ok(Some(_)) => {}
                Ok(None) => continue,
                Err(err) => {
                    if matches!(err, CoreError::PathRejected { reason: "reparse_point", .. }) {
                        report.skipped_reparse_points += 1;
                    }
                    first_err.get_or_insert(err);
                    continue;
                }
            }

            let account_dir = parent.join(account_id.as_str());
            let account_meta = match check_non_reparse_dir(&account_dir, "purge_account_blobs") {
                Ok(Some(meta)) => meta,
                Ok(None) => continue,
                Err(err) => {
                    if matches!(err, CoreError::PathRejected { reason: "reparse_point", .. }) {
                        report.skipped_reparse_points += 1;
                    }
                    first_err.get_or_insert(err);
                    continue;
                }
            };

            if let Err(err) = purge_dir_contents(&account_dir, &mut report) {
                first_err.get_or_insert(err);
                continue;
            }

            match remove_dir_clearing_readonly(&account_dir, &account_meta) {
                Ok(()) => report.removed_dirs += 1,
                Err(err) if is_benign_tmp_cleanup_err(&err) => {
                    if is_locked_or_access_err(&err) {
                        report.skipped_locked += 1;
                    }
                }
                Err(err) => {
                    first_err
                        .get_or_insert_with(|| CoreError::from_io("remove_account_blob_dir", &err));
                }
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(report)
    }

    /// Purges `blobs/<account_id>/<message_id>/` without following NTFS reparse points.
    ///
    /// Missing directories succeed as clean no-ops, and locked files are skipped without aborting.
    pub fn purge_message_blobs(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
    ) -> Result<PurgeReport, CoreError> {
        if check_non_reparse_dir(&self.root, "purge_message_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let blobs_root = self.blobs_dir();
        if check_non_reparse_dir(&blobs_root, "purge_message_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let account_dir = blobs_root.join(account_id.as_str());
        if check_non_reparse_dir(&account_dir, "purge_message_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let message_dir = account_dir.join(message_id.as_str());
        let Some(message_meta) = check_non_reparse_dir(&message_dir, "purge_message_blobs")? else {
            return Ok(PurgeReport::default());
        };

        let mut report = PurgeReport::default();
        purge_dir_contents(&message_dir, &mut report)?;

        match remove_dir_clearing_readonly(&message_dir, &message_meta) {
            Ok(()) => report.removed_dirs += 1,
            Err(err) if is_benign_tmp_cleanup_err(&err) => {
                if is_locked_or_access_err(&err) {
                    report.skipped_locked += 1;
                }
            }
            Err(err) => {
                return Err(CoreError::from_io("remove_message_blob_dir", &err));
            }
        }
        Ok(report)
    }
}

/// Ensures `dir` exists, is a real directory (not a file or reparse point), and enforces a user-only NTFS DACL.
pub fn ensure_protected_dir(dir: &Path) -> Result<(), CoreError> {
    let existed = check_non_reparse_dir(dir, "ensure_protected_dir")?.is_some();
    if !existed {
        fs::create_dir_all(dir).map_err(|err| CoreError::from_io("create_dir_all", &err))?;
    }
    check_non_reparse_dir(dir, "ensure_protected_dir")?;
    if existed && verify_protected_user_dacl(dir)? {
        return Ok(());
    }
    apply_protected_user_dacl(dir)
}

fn check_non_reparse_dir(path: &Path, op: &'static str) -> Result<Option<fs::Metadata>, CoreError> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                return Err(CoreError::PathRejected {
                    op,
                    reason: "reparse_point",
                });
            }
            if !meta.is_dir() {
                return Err(CoreError::PathRejected {
                    op,
                    reason: "not_a_directory",
                });
            }
            Ok(Some(meta))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(CoreError::from_io(op, &err)),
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

#[allow(clippy::permissions_set_readonly_false)]
fn remove_file_clearing_readonly(path: &Path, meta: &fs::Metadata) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(err) if is_locked_or_access_err(&err) && meta.permissions().readonly() => {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
            fs::remove_file(path)
        }
        other => other,
    }
}

#[allow(clippy::permissions_set_readonly_false)]
fn remove_dir_clearing_readonly(path: &Path, meta: &fs::Metadata) -> std::io::Result<()> {
    match fs::remove_dir(path) {
        Err(err) if is_locked_or_access_err(&err) && meta.permissions().readonly() => {
            let mut perms = meta.permissions();
            perms.set_readonly(false);
            let _ = fs::set_permissions(path, perms);
            fs::remove_dir(path)
        }
        other => other,
    }
}

fn purge_dir_contents(dir: &Path, report: &mut PurgeReport) -> Result<(), CoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) if is_locked_or_access_err(&err) => {
            report.skipped_locked += 1;
            return Ok(());
        }
        Err(err) => return Err(CoreError::from_io("read_dir_tmp", &err)),
    };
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
            match remove_dir_clearing_readonly(&path, &meta) {
                Ok(()) => report.removed_dirs += 1,
                Err(err) if is_benign_tmp_cleanup_err(&err) => {
                    if is_locked_or_access_err(&err) {
                        report.skipped_locked += 1;
                    }
                }
                Err(err) => return Err(CoreError::from_io("remove_tmp_dir", &err)),
            }
        } else {
            match remove_file_clearing_readonly(&path, &meta) {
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
    inspect_dacl_trustees(path, true, true)
}

fn inspect_dacl_trustees(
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

fn apply_protected_user_dacl(path: &Path) -> Result<(), CoreError> {
    apply_user_dacl(path, OBJECT_INHERIT_ACE | CONTAINER_INHERIT_ACE)
}

fn apply_user_dacl(path: &Path, inherit_flags: ACE_FLAGS) -> Result<(), CoreError> {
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

#[cfg(test)]
mod tests;
