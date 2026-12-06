//! Local storage path management, user-only NTFS DACLs, and safe temp cleanup.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::domain::{AccountId, AttachmentId, DraftId, MessageId, OutboxId};
use crate::error::CoreError;

mod win_security;

use win_security::apply_protected_user_dacl;
#[cfg(test)]
use win_security::{apply_user_dacl, inspect_dacl_trustees};
pub use win_security::{current_user_sid_bytes, verify_protected_user_dacl};

const APP_DIR_NAME: &str = "m41-mail";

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

    /// Writes a CSP-hardened Browser Fallback HTML snapshot as `<uuidv4>.html` with
    /// `create_new(true)` inside junction-checked (`!FILE_ATTRIBUTE_REPARSE_POINT`) `tmp/`.
    pub fn write_tmp_html_snapshot(&self, html: &str) -> Result<PathBuf, CoreError> {
        let tmp = self.tmp_dir();
        for dir in [self.root.as_path(), tmp.as_path()] {
            if check_non_reparse_dir(dir, "write_tmp_html_snapshot")?.is_none() {
                ensure_protected_dir(dir)?;
            }
        }

        let filename = format!("{}.html", uuid::Uuid::new_v4());
        let path = tmp.join(filename);
        let write_outcome = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(&path)?;
            file.write_all(html.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_outcome {
            let _ = fs::remove_file(&path);
            return Err(CoreError::from_io("write_tmp_html_snapshot", &err));
        }

        Ok(path)
    }

    /// Returns `tmp/open/` where safe attachments are staged before OS default-handler launch.
    pub fn tmp_open_dir(&self) -> PathBuf {
        self.tmp_dir().join("open")
    }

    /// Writes Windows Mark-of-the-Web (`:Zone.Identifier` NTFS Alternate Data Stream) with
    /// `ZoneId=3` (Internet Zone) using `OsString` concatenation so arbitrary paths never lose data.
    pub fn write_motw_zone_identifier(path: &Path) -> std::io::Result<()> {
        let mut ads = path.as_os_str().to_os_string();
        ads.push(":Zone.Identifier");
        let ads_path = PathBuf::from(ads);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&ads_path)?;
        file.write_all(b"[ZoneTransfer]\r\nZoneId=3\r\n")?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    }

    /// Exports a safe attachment into junction-checked `tmp/open/<uuidv4>/<sanitized_name>`
    /// with **fail-closed** Mark-of-the-Web (`:Zone.Identifier`). If ADS write fails, the staged
    /// file and UUIDv4 directory are removed immediately and an error is returned.
    pub fn export_tmp_open_attachment(
        &self,
        sanitized_name: &str,
        bytes: &[u8],
    ) -> Result<PathBuf, CoreError> {
        self.export_tmp_open_attachment_with_motw(
            sanitized_name,
            bytes,
            Self::write_motw_zone_identifier,
        )
    }

    pub(crate) fn export_tmp_open_attachment_with_motw<F>(
        &self,
        sanitized_name: &str,
        bytes: &[u8],
        write_motw: F,
    ) -> Result<PathBuf, CoreError>
    where
        F: FnOnce(&Path) -> std::io::Result<()>,
    {
        if sanitized_name.is_empty()
            || sanitized_name == "."
            || sanitized_name.ends_with(['.', ' '])
            || sanitized_name.contains(['/', '\\', ':', '\0'])
            || sanitized_name.contains("..")
            || sanitized_name.chars().any(char::is_control)
            || mail_render::attachments::sanitize_attachment_filename(sanitized_name)
                != sanitized_name
        {
            return Err(CoreError::PathRejected {
                op: "export_tmp_open_attachment",
                reason: "invalid_attachment_filename",
            });
        }

        let tmp = self.tmp_dir();
        let tmp_open = self.tmp_open_dir();
        for dir in [self.root.as_path(), tmp.as_path(), tmp_open.as_path()] {
            if check_non_reparse_dir(dir, "export_tmp_open_attachment")?.is_none() {
                ensure_protected_dir(dir)?;
            }
        }

        let session_dir = tmp_open.join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&session_dir)
            .map_err(|err| CoreError::from_io("export_tmp_open_attachment_mkdir", &err))?;
        if let Err(err) = check_non_reparse_dir(&session_dir, "export_tmp_open_attachment") {
            let _ = fs::remove_dir(&session_dir);
            return Err(err);
        }

        let file_path = session_dir.join(sanitized_name);
        let write_outcome = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
                .open(&file_path)?;
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_outcome {
            let _ = fs::remove_file(&file_path);
            let _ = fs::remove_dir(&session_dir);
            return Err(CoreError::from_io("export_tmp_open_attachment", &err));
        }

        if let Err(err) = write_motw(&file_path) {
            let _ = fs::remove_file(&file_path);
            let _ = fs::remove_dir(&session_dir);
            return Err(CoreError::from_io("export_tmp_open_attachment_motw", &err));
        }

        Ok(file_path)
    }

    /// Saves attachment bytes to a user-selected destination path and writes Mark-of-the-Web
    /// (`:Zone.Identifier`) **best-effort** (logging a strictly redacted warning without filename
    /// or path if ADS write fails on non-NTFS volumes).
    pub fn save_attachment_to_path(dest: &Path, bytes: &[u8]) -> Result<(), CoreError> {
        Self::save_attachment_to_path_with_motw(dest, bytes, Self::write_motw_zone_identifier)
    }

    pub(crate) fn save_attachment_to_path_with_motw<F>(
        dest: &Path,
        bytes: &[u8],
        write_motw: F,
    ) -> Result<(), CoreError>
    where
        F: FnOnce(&Path) -> std::io::Result<()>,
    {
        let parent_dir = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let temp_path = parent_dir.join(format!(".m41l-save-{}.part", uuid::Uuid::new_v4()));

        let write_outcome = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)?;
            file.write_all(bytes)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();

        if let Err(err) = write_outcome {
            let _ = fs::remove_file(&temp_path);
            return Err(CoreError::from_io("save_attachment_to_path", &err));
        }

        if let Err(err) = fs::rename(&temp_path, dest) {
            let _ = fs::remove_file(&temp_path);
            return Err(CoreError::from_io("save_attachment_to_path_rename", &err));
        }

        if write_motw(dest).is_err() {
            tracing::warn!(target: "mail_core::storage", "motw_ads_write_skipped");
        }

        Ok(())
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
            || blob_uuid.contains(['/', '\\', '.', ':', '\0'])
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

    /// Reads a cached blob from `blobs/<account_id>/<message_id>/<blob_uuid>.bin` while rejecting
    /// invalid UUIDs and NTFS reparse points along the directory chain and file itself.
    pub fn read_blob_verified(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        blob_uuid: &str,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        if blob_uuid.is_empty()
            || blob_uuid.contains(['/', '\\', '.', ':', '\0'])
            || blob_uuid.chars().any(char::is_control)
        {
            return Err(CoreError::PathRejected {
                op: "read_blob_verified",
                reason: "invalid_blob_uuid",
            });
        }

        let blobs_root = self.blobs_dir();
        let account_dir = blobs_root.join(account_id.as_str());
        let message_dir = account_dir.join(message_id.as_str());

        for dir in [
            self.root.as_path(),
            blobs_root.as_path(),
            account_dir.as_path(),
            message_dir.as_path(),
        ] {
            if check_non_reparse_dir(dir, "read_blob_verified")?.is_none() {
                return Ok(None);
            }
        }

        let final_path = message_dir.join(format!("{blob_uuid}.bin"));
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&final_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(CoreError::from_io("read_blob_verified_open", &err)),
        };
        let meta = file
            .metadata()
            .map_err(|err| CoreError::from_io("read_blob_verified_meta", &err))?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(CoreError::PathRejected {
                op: "read_blob_verified",
                reason: "reparse_point_rejected",
            });
        }
        if !meta.is_file() {
            return Ok(None);
        }

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| CoreError::from_io("read_blob_verified", &err))?;
        Ok(Some(bytes))
    }

    /// Returns `draft_blobs/<account_id>/<draft_id>/`.
    pub fn draft_blob_dir(&self, account_id: &AccountId, draft_id: &DraftId) -> PathBuf {
        self.draft_blobs_dir()
            .join(account_id.as_str())
            .join(draft_id.as_str())
    }

    /// Returns `draft_blobs/<account_id>/<draft_id>/<attachment_id>.bin`.
    pub fn draft_blob_path(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        attachment_id: &AttachmentId,
    ) -> PathBuf {
        self.draft_blob_dir(account_id, draft_id)
            .join(format!("{}.bin", attachment_id.as_str()))
    }

    /// Copy-Commit-Sweep write for `draft_blobs/<account_id>/<draft_id>/<attachment_id>.bin`.
    pub fn write_draft_blob_atomic(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        attachment_id: &AttachmentId,
        bytes: &[u8],
    ) -> Result<PathBuf, CoreError> {
        let dir = self.prepare_draft_blob_dir(account_id, draft_id, "write_draft_blob_atomic")?;
        let part_path = dir.join(format!("{}.part", attachment_id.as_str()));
        let final_path = dir.join(format!("{}.bin", attachment_id.as_str()));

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
            return Err(CoreError::from_io("write_draft_blob_atomic", &err));
        }

        if let Err(err) = fs::rename(&part_path, &final_path) {
            let _ = fs::remove_file(&part_path);
            return Err(CoreError::from_io("write_draft_blob_atomic_rename", &err));
        }
        Ok(final_path)
    }

    /// Streams a picked local file into the draft blob store with the same `.part` -> rename sweep.
    pub fn copy_draft_blob_from_path(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        attachment_id: &AttachmentId,
        source: &Path,
    ) -> Result<(PathBuf, u64), CoreError> {
        let dir = self.prepare_draft_blob_dir(account_id, draft_id, "copy_draft_blob_from_path")?;
        let part_path = dir.join(format!("{}.part", attachment_id.as_str()));
        let final_path = dir.join(format!("{}.bin", attachment_id.as_str()));

        let copy_outcome = (|| -> std::io::Result<u64> {
            let mut src = fs::File::open(source)?;
            let mut dst = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&part_path)?;
            let size = std::io::copy(&mut src, &mut dst)?;
            dst.flush()?;
            dst.sync_all()?;
            Ok(size)
        })();

        let size = match copy_outcome {
            Ok(size) => size,
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                return Err(CoreError::from_io("copy_draft_blob_from_path", &err));
            }
        };

        if let Err(err) = fs::rename(&part_path, &final_path) {
            let _ = fs::remove_file(&part_path);
            return Err(CoreError::from_io("copy_draft_blob_from_path_rename", &err));
        }
        Ok((final_path, size))
    }

    /// Reads `draft_blobs/<account_id>/<draft_id>/<attachment_id>.bin` with reparse-point rejection.
    pub fn read_draft_blob_verified(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        attachment_id: &AttachmentId,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        let draft_root = self.draft_blobs_dir();
        let account_dir = draft_root.join(account_id.as_str());
        let draft_dir = account_dir.join(draft_id.as_str());
        for dir in [
            self.root.as_path(),
            draft_root.as_path(),
            account_dir.as_path(),
            draft_dir.as_path(),
        ] {
            if check_non_reparse_dir(dir, "read_draft_blob_verified")?.is_none() {
                return Ok(None);
            }
        }

        let final_path = draft_dir.join(format!("{}.bin", attachment_id.as_str()));
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&final_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(CoreError::from_io("read_draft_blob_verified_open", &err)),
        };
        let meta = file
            .metadata()
            .map_err(|err| CoreError::from_io("read_draft_blob_verified_meta", &err))?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(CoreError::PathRejected {
                op: "read_draft_blob_verified",
                reason: "reparse_point_rejected",
            });
        }
        if !meta.is_file() {
            return Ok(None);
        }

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| CoreError::from_io("read_draft_blob_verified", &err))?;
        Ok(Some(bytes))
    }

    /// Returns `true` when the draft attachment blob exists as a real file.
    pub fn draft_blob_exists(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        attachment_id: &AttachmentId,
    ) -> bool {
        let path = self.draft_blob_path(account_id, draft_id, attachment_id);
        fs::symlink_metadata(&path)
            .map(|meta| {
                meta.is_file() && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
            })
            .unwrap_or(false)
    }

    /// Returns `outbox_blobs/<account_id>/<outbox_id>/`.
    pub fn outbox_blob_dir(&self, account_id: &AccountId, outbox_id: &OutboxId) -> PathBuf {
        self.outbox_blobs_dir()
            .join(account_id.as_str())
            .join(outbox_id.as_str())
    }

    /// Returns `outbox_blobs/<account_id>/<outbox_id>/sent.eml`.
    pub fn outbox_eml_path(&self, account_id: &AccountId, outbox_id: &OutboxId) -> PathBuf {
        self.outbox_blob_dir(account_id, outbox_id).join("sent.eml")
    }

    /// Returns `outbox_blobs/<account_id>/<outbox_id>/<attachment_id>.bin`.
    pub fn outbox_attachment_path(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        attachment_id: &AttachmentId,
    ) -> PathBuf {
        self.outbox_blob_dir(account_id, outbox_id)
            .join(format!("{}.bin", attachment_id.as_str()))
    }

    /// Copy-Commit-Sweep write for `outbox_blobs/<account_id>/<outbox_id>/sent.eml`.
    pub fn write_outbox_eml_atomic(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        bytes: &[u8],
    ) -> Result<PathBuf, CoreError> {
        let dir = self.prepare_outbox_blob_dir(account_id, outbox_id, "write_outbox_eml_atomic")?;
        write_part_and_rename(&dir, "sent.eml", bytes, "write_outbox_eml_atomic")
    }

    /// Copy-Commit-Sweep write for one outbox attachment snapshot.
    pub fn write_outbox_attachment_atomic(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        attachment_id: &AttachmentId,
        bytes: &[u8],
    ) -> Result<PathBuf, CoreError> {
        let dir =
            self.prepare_outbox_blob_dir(account_id, outbox_id, "write_outbox_attachment_atomic")?;
        write_part_and_rename(
            &dir,
            &format!("{}.bin", attachment_id.as_str()),
            bytes,
            "write_outbox_attachment_atomic",
        )
    }

    /// Reads `outbox_blobs/<account_id>/<outbox_id>/sent.eml` with reparse-point rejection.
    pub fn read_outbox_eml_verified(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        let dir = self.outbox_blob_dir(account_id, outbox_id);
        self.read_outbox_file_verified(&dir, "sent.eml", "read_outbox_eml_verified")
    }

    /// Reads one outbox attachment snapshot with reparse-point rejection.
    pub fn read_outbox_attachment_verified(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        attachment_id: &AttachmentId,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        let dir = self.outbox_blob_dir(account_id, outbox_id);
        self.read_outbox_file_verified(
            &dir,
            &format!("{}.bin", attachment_id.as_str()),
            "read_outbox_attachment_verified",
        )
    }

    /// Returns `true` when `sent.eml` exists as a real file.
    pub fn outbox_eml_exists(&self, account_id: &AccountId, outbox_id: &OutboxId) -> bool {
        let path = self.outbox_eml_path(account_id, outbox_id);
        fs::symlink_metadata(&path)
            .map(|meta| {
                meta.is_file() && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
            })
            .unwrap_or(false)
    }

    /// Purges `outbox_blobs/<account_id>/<outbox_id>/` without following reparse points.
    pub fn purge_outbox_blobs(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
    ) -> Result<PurgeReport, CoreError> {
        if check_non_reparse_dir(&self.root, "purge_outbox_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let outbox_root = self.outbox_blobs_dir();
        if check_non_reparse_dir(&outbox_root, "purge_outbox_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let account_dir = outbox_root.join(account_id.as_str());
        if check_non_reparse_dir(&account_dir, "purge_outbox_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let outbox_dir = account_dir.join(outbox_id.as_str());
        let Some(outbox_meta) = check_non_reparse_dir(&outbox_dir, "purge_outbox_blobs")? else {
            return Ok(PurgeReport::default());
        };

        let mut report = PurgeReport::default();
        purge_dir_contents(&outbox_dir, &mut report)?;
        match remove_dir_clearing_readonly(&outbox_dir, &outbox_meta) {
            Ok(()) => report.removed_dirs += 1,
            Err(err) if is_benign_tmp_cleanup_err(&err) => {
                if is_locked_or_access_err(&err) {
                    report.skipped_locked += 1;
                }
            }
            Err(err) => return Err(CoreError::from_io("remove_outbox_blob_dir", &err)),
        }
        if let Ok(account_meta) = fs::symlink_metadata(&account_dir) {
            let _ = remove_dir_clearing_readonly(&account_dir, &account_meta);
        }
        Ok(report)
    }

    fn prepare_outbox_blob_dir(
        &self,
        account_id: &AccountId,
        outbox_id: &OutboxId,
        op: &'static str,
    ) -> Result<PathBuf, CoreError> {
        let outbox_root = self.outbox_blobs_dir();
        let account_dir = outbox_root.join(account_id.as_str());
        let outbox_dir = account_dir.join(outbox_id.as_str());
        for dir in [
            self.root.as_path(),
            outbox_root.as_path(),
            account_dir.as_path(),
            outbox_dir.as_path(),
        ] {
            if check_non_reparse_dir(dir, op)?.is_none() {
                fs::create_dir_all(dir).map_err(|err| CoreError::from_io(op, &err))?;
                check_non_reparse_dir(dir, op)?;
            }
        }
        Ok(outbox_dir)
    }

    fn read_outbox_file_verified(
        &self,
        outbox_dir: &Path,
        file_name: &str,
        op: &'static str,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        let outbox_root = self.outbox_blobs_dir();
        let account_dir = outbox_dir
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| outbox_root.clone());
        for dir in [
            self.root.as_path(),
            outbox_root.as_path(),
            account_dir.as_path(),
            outbox_dir,
        ] {
            if check_non_reparse_dir(dir, op)?.is_none() {
                return Ok(None);
            }
        }

        let final_path = outbox_dir.join(file_name);
        let mut file = match fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&final_path)
        {
            Ok(f) => f,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(CoreError::from_io(op, &err)),
        };
        let meta = file
            .metadata()
            .map_err(|err| CoreError::from_io(op, &err))?;
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(CoreError::PathRejected {
                op,
                reason: "reparse_point_rejected",
            });
        }
        if !meta.is_file() {
            return Ok(None);
        }

        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)
            .map_err(|err| CoreError::from_io(op, &err))?;
        Ok(Some(bytes))
    }

    /// Purges `draft_blobs/<account_id>/<draft_id>/` without following reparse points.
    pub fn purge_draft_blobs(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
    ) -> Result<PurgeReport, CoreError> {
        if check_non_reparse_dir(&self.root, "purge_draft_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let draft_root = self.draft_blobs_dir();
        if check_non_reparse_dir(&draft_root, "purge_draft_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let account_dir = draft_root.join(account_id.as_str());
        if check_non_reparse_dir(&account_dir, "purge_draft_blobs")?.is_none() {
            return Ok(PurgeReport::default());
        }
        let draft_dir = account_dir.join(draft_id.as_str());
        let Some(draft_meta) = check_non_reparse_dir(&draft_dir, "purge_draft_blobs")? else {
            return Ok(PurgeReport::default());
        };

        let mut report = PurgeReport::default();
        purge_dir_contents(&draft_dir, &mut report)?;
        match remove_dir_clearing_readonly(&draft_dir, &draft_meta) {
            Ok(()) => report.removed_dirs += 1,
            Err(err) if is_benign_tmp_cleanup_err(&err) => {
                if is_locked_or_access_err(&err) {
                    report.skipped_locked += 1;
                }
            }
            Err(err) => return Err(CoreError::from_io("remove_draft_blob_dir", &err)),
        }
        // A concurrent purge may have already removed the shared account directory.
        if let Ok(account_meta) = fs::symlink_metadata(&account_dir) {
            let _ = remove_dir_clearing_readonly(&account_dir, &account_meta);
        }
        Ok(report)
    }

    /// Startup orphan GC for `draft_blobs/<account_id>/<draft_id>/<attachment_id>.bin`.
    pub fn gc_orphan_draft_blobs(
        &self,
        referenced_blobs: &HashSet<(String, String, String)>,
    ) -> Result<PurgeReport, CoreError> {
        let mut report = PurgeReport::default();
        if check_non_reparse_dir(&self.root, "gc_orphan_draft_blobs")?.is_none() {
            return Ok(report);
        }
        let draft_root = self.draft_blobs_dir();
        if check_non_reparse_dir(&draft_root, "gc_orphan_draft_blobs")?.is_none() {
            return Ok(report);
        }

        let account_entries = match fs::read_dir(&draft_root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(err) => return Err(CoreError::from_io("gc_orphan_draft_blobs_read", &err)),
        };

        for acct_res in account_entries {
            let acct_entry =
                acct_res.map_err(|err| CoreError::from_io("gc_orphan_draft_blobs_entry", &err))?;
            let acct_path = acct_entry.path();
            let acct_meta = match fs::symlink_metadata(&acct_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(CoreError::from_io("gc_orphan_draft_blobs_meta", &err)),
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

            let draft_entries = match fs::read_dir(&acct_path) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) if is_locked_or_access_err(&err) => {
                    report.skipped_locked += 1;
                    continue;
                }
                Err(err) => {
                    return Err(CoreError::from_io("gc_orphan_draft_blobs_read_acct", &err));
                }
            };

            for draft_res in draft_entries {
                let draft_entry = draft_res
                    .map_err(|err| CoreError::from_io("gc_orphan_draft_blobs_draft_entry", &err))?;
                let draft_path = draft_entry.path();
                let draft_meta = match fs::symlink_metadata(&draft_path) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(CoreError::from_io("gc_orphan_draft_blobs_draft_meta", &err));
                    }
                };
                if (draft_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    report.skipped_reparse_points += 1;
                    continue;
                }
                if !draft_meta.is_dir() {
                    if remove_file_clearing_readonly(&draft_path, &draft_meta).is_ok() {
                        report.removed_files += 1;
                    }
                    continue;
                }
                let draft_name = draft_entry.file_name().to_string_lossy().into_owned();

                let file_entries = match fs::read_dir(&draft_path) {
                    Ok(entries) => entries,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) if is_locked_or_access_err(&err) => {
                        report.skipped_locked += 1;
                        continue;
                    }
                    Err(err) => {
                        return Err(CoreError::from_io("gc_orphan_draft_blobs_read_draft", &err));
                    }
                };

                for file_res in file_entries {
                    let file_entry = file_res.map_err(|err| {
                        CoreError::from_io("gc_orphan_draft_blobs_file_entry", &err)
                    })?;
                    let file_path = file_entry.path();
                    let file_meta = match fs::symlink_metadata(&file_path) {
                        Ok(meta) => meta,
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                        Err(err) => {
                            return Err(CoreError::from_io(
                                "gc_orphan_draft_blobs_file_meta",
                                &err,
                            ));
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
                            draft_name.clone(),
                            uuid.to_owned(),
                        ))
                    });
                    if !keep {
                        match remove_file_clearing_readonly(&file_path, &file_meta) {
                            Ok(()) => report.removed_files += 1,
                            Err(err) if is_locked_or_access_err(&err) => report.skipped_locked += 1,
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => {
                                return Err(CoreError::from_io(
                                    "gc_orphan_draft_blobs_remove",
                                    &err,
                                ));
                            }
                        }
                    }
                }

                match remove_dir_clearing_readonly(&draft_path, &draft_meta) {
                    Ok(()) => report.removed_dirs += 1,
                    Err(err) if is_benign_tmp_cleanup_err(&err) => {}
                    Err(err) => {
                        return Err(CoreError::from_io(
                            "gc_orphan_draft_blobs_rmdir_draft",
                            &err,
                        ));
                    }
                }
            }

            match remove_dir_clearing_readonly(&acct_path, &acct_meta) {
                Ok(()) => report.removed_dirs += 1,
                Err(err) if is_benign_tmp_cleanup_err(&err) => {}
                Err(err) => {
                    return Err(CoreError::from_io("gc_orphan_draft_blobs_rmdir_acct", &err));
                }
            }
        }

        Ok(report)
    }

    /// Startup orphan GC for `outbox_blobs/<account_id>/<outbox_id>/`.
    ///
    /// Keeps directories referenced by live `outbox_items` rows and pending `append_to_sent`
    /// ops, removes leftover `.part` files inside kept directories, and purges the rest.
    pub fn gc_orphan_outbox_blobs(
        &self,
        referenced_blobs: &HashSet<(String, String)>,
    ) -> Result<PurgeReport, CoreError> {
        let mut report = PurgeReport::default();
        if check_non_reparse_dir(&self.root, "gc_orphan_outbox_blobs")?.is_none() {
            return Ok(report);
        }
        let outbox_root = self.outbox_blobs_dir();
        if check_non_reparse_dir(&outbox_root, "gc_orphan_outbox_blobs")?.is_none() {
            return Ok(report);
        }

        let account_entries = match fs::read_dir(&outbox_root) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(report),
            Err(err) => return Err(CoreError::from_io("gc_orphan_outbox_blobs_read", &err)),
        };

        for acct_res in account_entries {
            let acct_entry =
                acct_res.map_err(|err| CoreError::from_io("gc_orphan_outbox_blobs_entry", &err))?;
            let acct_path = acct_entry.path();
            let acct_meta = match fs::symlink_metadata(&acct_path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(CoreError::from_io("gc_orphan_outbox_blobs_meta", &err)),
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

            let outbox_entries = match fs::read_dir(&acct_path) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) if is_locked_or_access_err(&err) => {
                    report.skipped_locked += 1;
                    continue;
                }
                Err(err) => {
                    return Err(CoreError::from_io("gc_orphan_outbox_blobs_read_acct", &err));
                }
            };

            for outbox_res in outbox_entries {
                let outbox_entry = outbox_res.map_err(|err| {
                    CoreError::from_io("gc_orphan_outbox_blobs_outbox_entry", &err)
                })?;
                let outbox_path = outbox_entry.path();
                let outbox_meta = match fs::symlink_metadata(&outbox_path) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        return Err(CoreError::from_io(
                            "gc_orphan_outbox_blobs_outbox_meta",
                            &err,
                        ));
                    }
                };
                if (outbox_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    report.skipped_reparse_points += 1;
                    continue;
                }
                if !outbox_meta.is_dir() {
                    if remove_file_clearing_readonly(&outbox_path, &outbox_meta).is_ok() {
                        report.removed_files += 1;
                    }
                    continue;
                }
                let outbox_name = outbox_entry.file_name().to_string_lossy().into_owned();

                if referenced_blobs.contains(&(acct_name.clone(), outbox_name.clone())) {
                    remove_part_files(&outbox_path, &mut report)?;
                    continue;
                }

                purge_dir_contents(&outbox_path, &mut report)?;
                match remove_dir_clearing_readonly(&outbox_path, &outbox_meta) {
                    Ok(()) => report.removed_dirs += 1,
                    Err(err) if is_benign_tmp_cleanup_err(&err) => {}
                    Err(err) => {
                        return Err(CoreError::from_io(
                            "gc_orphan_outbox_blobs_rmdir_outbox",
                            &err,
                        ));
                    }
                }
            }

            match remove_dir_clearing_readonly(&acct_path, &acct_meta) {
                Ok(()) => report.removed_dirs += 1,
                Err(err) if is_benign_tmp_cleanup_err(&err) => {}
                Err(err) => {
                    return Err(CoreError::from_io(
                        "gc_orphan_outbox_blobs_rmdir_acct",
                        &err,
                    ));
                }
            }
        }

        Ok(report)
    }

    fn prepare_draft_blob_dir(
        &self,
        account_id: &AccountId,
        draft_id: &DraftId,
        op: &'static str,
    ) -> Result<PathBuf, CoreError> {
        let draft_root = self.draft_blobs_dir();
        let account_dir = draft_root.join(account_id.as_str());
        let draft_dir = account_dir.join(draft_id.as_str());
        for dir in [
            self.root.as_path(),
            draft_root.as_path(),
            account_dir.as_path(),
            draft_dir.as_path(),
        ] {
            if check_non_reparse_dir(dir, op)?.is_none() {
                fs::create_dir_all(dir).map_err(|err| CoreError::from_io(op, &err))?;
                check_non_reparse_dir(dir, op)?;
            }
        }
        Ok(draft_dir)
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

        for parent in [
            self.blobs_dir(),
            self.draft_blobs_dir(),
            self.outbox_blobs_dir(),
        ] {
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

fn write_part_and_rename(
    dir: &Path,
    file_name: &str,
    bytes: &[u8],
    op: &'static str,
) -> Result<PathBuf, CoreError> {
    let part_path = dir.join(format!("{file_name}.part"));
    let final_path = dir.join(file_name);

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
        return Err(CoreError::from_io(op, &err));
    }

    if let Err(err) = fs::rename(&part_path, &final_path) {
        let _ = fs::remove_file(&part_path);
        return Err(CoreError::from_io(op, &err));
    }
    Ok(final_path)
}

fn remove_part_files(dir: &Path, report: &mut PurgeReport) -> Result<(), CoreError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) if is_locked_or_access_err(&err) => {
            report.skipped_locked += 1;
            return Ok(());
        }
        Err(err) => return Err(CoreError::from_io("read_dir_outbox_gc", &err)),
    };
    for entry_res in entries {
        let entry = entry_res.map_err(|err| CoreError::from_io("outbox_gc_entry", &err))?;
        let path = entry.path();
        if !path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".part"))
        {
            continue;
        }
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(CoreError::from_io("outbox_gc_part_meta", &err)),
        };
        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            report.skipped_reparse_points += 1;
            continue;
        }
        match remove_file_clearing_readonly(&path, &meta) {
            Ok(()) => report.removed_files += 1,
            Err(err) if is_locked_or_access_err(&err) => report.skipped_locked += 1,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(CoreError::from_io("outbox_gc_part_remove", &err)),
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests;
