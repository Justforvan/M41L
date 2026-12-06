use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::domain::{AccountId, AttachmentId, DraftId};
use crate::error::CoreError;

use super::{
    AppPaths, PurgeReport, check_non_reparse_dir, is_benign_tmp_cleanup_err,
    is_locked_or_access_err, purge_dir_contents, remove_dir_clearing_readonly,
    remove_file_clearing_readonly,
};

impl AppPaths {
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
}
