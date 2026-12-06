use std::fs;
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::domain::{AccountId, AttachmentId, OutboxId};
use crate::error::CoreError;

use super::{
    AppPaths, PurgeReport, check_non_reparse_dir, is_benign_tmp_cleanup_err,
    is_locked_or_access_err, purge_dir_contents, remove_dir_clearing_readonly,
};

impl AppPaths {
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
