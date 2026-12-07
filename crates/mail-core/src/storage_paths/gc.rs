use std::collections::HashSet;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::Path;

use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

use crate::domain::{AccountId, MessageId};
use crate::error::CoreError;

use super::{
    AppPaths, PurgeReport, check_non_reparse_dir, is_benign_tmp_cleanup_err,
    is_locked_or_access_err, purge_dir_contents, remove_dir_clearing_readonly,
    remove_file_clearing_readonly,
};

impl AppPaths {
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
                    if matches!(
                        err,
                        CoreError::PathRejected {
                            reason: "reparse_point",
                            ..
                        }
                    ) {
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
                    if matches!(
                        err,
                        CoreError::PathRejected {
                            reason: "reparse_point",
                            ..
                        }
                    ) {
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
