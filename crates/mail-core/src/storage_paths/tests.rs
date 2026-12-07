use std::fs::{File, OpenOptions};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::process::Command;

use windows::Win32::Security::ACE_FLAGS;

use super::{
    AppPaths, PurgeReport, apply_user_dacl, ensure_protected_dir, inspect_dacl_trustees,
    is_reparse_point, verify_protected_user_dacl,
};
use std::collections::HashSet;

use crate::domain::{AccountId, AttachmentId, DraftId, OutboxId};
use crate::error::CoreError;

fn unique_temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("m41l-test-{label}-{}", uuid::Uuid::new_v4()));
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
    paths
        .ensure_protected_dirs()
        .expect("ensure protected dirs");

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
fn verify_protected_user_dacl_checks_inheritance_and_child_files_inherit_restricted_trustees() {
    let root = unique_temp_dir("dacl-inherit");
    let dir = root.join("protected-dir");
    ensure_protected_dir(&dir).expect("create protected dir");
    assert!(verify_protected_user_dacl(&dir).expect("verify protected dir"));

    // Repeated call on an already-protected dir succeeds via the verification fast path.
    ensure_protected_dir(&dir).expect("repeated ensure on protected dir");
    assert!(verify_protected_user_dacl(&dir).expect("verify protected dir after repeat"));

    let child_file = dir.join("inherited.eml");
    std::fs::write(&child_file, b"payload").expect("write child file");
    assert!(
        inspect_dacl_trustees(&child_file, false, false).expect("inspect child file DACL"),
        "child file must inherit only user, SYSTEM, and Administrators trustees"
    );

    // A protected DACL missing OBJECT_INHERIT_ACE/CONTAINER_INHERIT_ACE must fail verification
    // and be repaired by ensure_protected_dir.
    let no_inherit_dir = root.join("no-inherit-dir");
    std::fs::create_dir_all(&no_inherit_dir).expect("create no-inherit dir");
    apply_user_dacl(&no_inherit_dir, ACE_FLAGS(0)).expect("apply non-inheriting DACL");
    assert!(
        !verify_protected_user_dacl(&no_inherit_dir).expect("verify non-inheriting DACL"),
        "DACL without inheritance flags must not pass verification"
    );
    ensure_protected_dir(&no_inherit_dir).expect("repair non-inheriting dir");
    assert!(verify_protected_user_dacl(&no_inherit_dir).expect("verify repaired DACL"));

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
        .truncate(true)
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
    assert!(
        preserved.exists(),
        "junction target file must remain intact"
    );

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
fn purge_tmp_dir_rejects_junction_at_app_root_and_preserves_external_sentinel() {
    let root = unique_temp_dir("tmp-approot-junction");
    let external_root = root.join("external-app-root");
    let external_tmp = external_root.join("tmp");
    std::fs::create_dir_all(&external_tmp).expect("create external tmp");
    let sentinel = external_tmp.join("sentinel.txt");
    std::fs::write(&sentinel, b"do-not-delete").expect("write external sentinel");

    let junc_root = root.join("m41-mail");
    create_junction(&junc_root, &external_root);
    let paths = AppPaths::from_root(&junc_root);

    let err = paths
        .purge_tmp_dir()
        .expect_err("junction at self.root must be rejected");
    assert_eq!(
        err,
        CoreError::PathRejected {
            op: "purge_tmp_dir",
            reason: "reparse_point",
        }
    );
    assert!(
        sentinel.exists(),
        "external tmp/sentinel.txt must remain intact"
    );

    // Missing self.root succeeds as a clean no-op.
    let missing_paths = AppPaths::from_root(root.join("does-not-exist"));
    assert_eq!(
        missing_paths
            .purge_tmp_dir()
            .expect("missing root is no-op"),
        PurgeReport::default()
    );

    // Regular file at self.root rejects with not_a_directory.
    let file_root = root.join("root-is-file");
    std::fs::write(&file_root, b"not-a-dir").expect("write file root");
    let file_paths = AppPaths::from_root(&file_root);
    assert_eq!(
        file_paths
            .purge_tmp_dir()
            .expect_err("regular file at self.root must fail"),
        CoreError::PathRejected {
            op: "purge_tmp_dir",
            reason: "not_a_directory",
        }
    );

    let _ = std::fs::remove_dir(&junc_root);
    let _ = std::fs::remove_dir_all(&root);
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
        .truncate(true)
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
        .truncate(true)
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
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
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

    let report = paths
        .purge_tmp_dir()
        .expect("purge skips access-denied entries");
    assert_eq!(report.skipped_locked, 1);

    drop(held_delete_handle);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn purge_account_blobs_handles_missing_dirs_normal_files_locked_files_and_sibling_accounts() {
    let root = unique_temp_dir("acct-blobs");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let target = AccountId::new_v7();
    let sibling = AccountId::new_v7();

    // Missing per-account directories succeed as clean no-ops.
    let empty_report = paths
        .purge_account_blobs(&target)
        .expect("missing blob dirs succeed");
    assert_eq!(empty_report.removed_files, 0);
    assert_eq!(empty_report.removed_dirs, 0);
    assert_eq!(empty_report.skipped_locked, 0);
    assert_eq!(empty_report.skipped_reparse_points, 0);

    // Populate all 3 blob buckets for target and sibling accounts.
    for dir in paths.account_blob_dirs(&target) {
        let nested = dir.join("nested");
        std::fs::create_dir_all(&nested).expect("create target dir");
        std::fs::write(nested.join("payload.eml"), b"target-data").expect("write target file");
    }
    for dir in paths.account_blob_dirs(&sibling) {
        std::fs::create_dir_all(&dir).expect("create sibling dir");
        std::fs::write(dir.join("keep.eml"), b"sibling-data").expect("write sibling file");
    }

    // Hold an exclusive lock on one file inside draft_blobs/<target>/.
    let locked_file = paths
        .draft_blobs_dir()
        .join(target.as_str())
        .join("open.bin");
    let locked_handle = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .share_mode(0)
        .open(&locked_file)
        .expect("lock draft blob");

    let report = paths
        .purge_account_blobs(&target)
        .expect("purge tolerates locked files");
    assert_eq!(report.removed_files, 3);
    assert_eq!(report.skipped_locked, 1);
    assert_eq!(report.skipped_reparse_points, 0);

    // Unlocked account dirs are completely removed; locked dir preserves only locked file.
    assert!(!paths.blobs_dir().join(target.as_str()).exists());
    assert!(!paths.outbox_blobs_dir().join(target.as_str()).exists());
    assert!(locked_file.exists());

    // Sibling account blob directories and files remain untouched.
    for dir in paths.account_blob_dirs(&sibling) {
        assert!(dir.join("keep.eml").exists());
    }

    drop(locked_handle);
    let final_report = paths
        .purge_account_blobs(&target)
        .expect("second purge removes previously locked draft dir");
    assert_eq!(final_report.removed_files, 1);
    assert_eq!(final_report.removed_dirs, 1);
    assert!(!paths.draft_blobs_dir().join(target.as_str()).exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn purge_account_blobs_clears_readonly_attribute_and_deletes_files() {
    let root = unique_temp_dir("acct-blobs-readonly");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let acct = AccountId::new_v7();
    let acct_blobs = paths.blobs_dir().join(acct.as_str());
    let ro_sub = acct_blobs.join("ro_sub");
    std::fs::create_dir_all(&ro_sub).expect("create ro_sub");

    let ro_file = ro_sub.join("readonly.eml");
    std::fs::write(&ro_file, b"readonly-body").expect("write readonly file");
    let mut file_perms = std::fs::metadata(&ro_file)
        .expect("readonly file metadata")
        .permissions();
    file_perms.set_readonly(true);
    std::fs::set_permissions(&ro_file, file_perms).expect("set file readonly");

    let mut dir_perms = std::fs::metadata(&ro_sub)
        .expect("readonly dir metadata")
        .permissions();
    dir_perms.set_readonly(true);
    std::fs::set_permissions(&ro_sub, dir_perms).expect("set dir readonly");

    let report = paths
        .purge_account_blobs(&acct)
        .expect("purge clears readonly and deletes");
    assert!(report.removed_files >= 1);
    assert_eq!(report.skipped_locked, 0);
    assert!(!ro_file.exists());
    assert!(!acct_blobs.exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn purge_account_blobs_never_follows_junction_at_or_inside_account_dir() {
    // (a) Junction directly at blobs/<account_id> rejects with PathRejected, preserves sentinel,
    //     and still purges real sibling draft_blobs/<account_id> and outbox_blobs/<account_id>.
    let root_a = unique_temp_dir("acct-blobs-junc-root");
    let paths_a = AppPaths::from_root(root_a.join("m41-mail"));
    paths_a.ensure_protected_dirs().expect("ensure dirs");

    let acct_a = AccountId::new_v7();
    let external_a = root_a.join("external-sentinel-a");
    std::fs::create_dir_all(&external_a).expect("create external");
    let sentinel_a = external_a.join("sentinel.txt");
    std::fs::write(&sentinel_a, b"do-not-delete").expect("write sentinel");

    let junc_blobs = paths_a.blobs_dir().join(acct_a.as_str());
    create_junction(&junc_blobs, &external_a);
    assert!(is_reparse_point(&junc_blobs).expect("check junction"));

    let draft_dir = paths_a.draft_blobs_dir().join(acct_a.as_str());
    let outbox_dir = paths_a.outbox_blobs_dir().join(acct_a.as_str());
    std::fs::create_dir_all(&draft_dir).expect("create draft dir");
    std::fs::create_dir_all(&outbox_dir).expect("create outbox dir");
    std::fs::write(draft_dir.join("d.eml"), b"draft").expect("write draft");
    std::fs::write(outbox_dir.join("o.eml"), b"outbox").expect("write outbox");

    let err = paths_a
        .purge_account_blobs(&acct_a)
        .expect_err("junction at blobs/<id> must return PathRejected");
    assert_eq!(
        err,
        CoreError::PathRejected {
            op: "purge_account_blobs",
            reason: "reparse_point",
        }
    );
    assert!(sentinel_a.exists(), "sentinel behind junction must survive");
    assert!(
        !draft_dir.exists(),
        "real sibling draft_blobs/<id> must still be purged"
    );
    assert!(
        !outbox_dir.exists(),
        "real sibling outbox_blobs/<id> must still be purged"
    );

    let _ = std::fs::remove_dir(&junc_blobs);
    let _ = std::fs::remove_dir_all(&root_a);

    // (b) Junction inside blobs/<account_id>/escape skips the junction, preserves sentinel,
    //     and still purges sibling normal files and sibling draft/outbox blob directories.
    let root_b = unique_temp_dir("acct-blobs-junc-child");
    let paths_b = AppPaths::from_root(root_b.join("m41-mail"));
    paths_b.ensure_protected_dirs().expect("ensure dirs");

    let acct_b = AccountId::new_v7();
    let external_b = root_b.join("external-sentinel-b");
    std::fs::create_dir_all(&external_b).expect("create external");
    let sentinel_b = external_b.join("sentinel.txt");
    std::fs::write(&sentinel_b, b"keep").expect("write sentinel");

    let blobs_b = paths_b.blobs_dir().join(acct_b.as_str());
    let draft_b = paths_b.draft_blobs_dir().join(acct_b.as_str());
    let outbox_b = paths_b.outbox_blobs_dir().join(acct_b.as_str());
    std::fs::create_dir_all(&blobs_b).expect("create blobs");
    std::fs::create_dir_all(&draft_b).expect("create draft");
    std::fs::create_dir_all(&outbox_b).expect("create outbox");
    let normal_file = blobs_b.join("normal.eml");
    std::fs::write(&normal_file, b"delete-me").expect("write normal");
    std::fs::write(draft_b.join("d.eml"), b"d").expect("write draft");
    std::fs::write(outbox_b.join("o.eml"), b"o").expect("write outbox");

    let child_junc = blobs_b.join("escape");
    create_junction(&child_junc, &external_b);

    let report_b = paths_b
        .purge_account_blobs(&acct_b)
        .expect("child junction skipped cleanly");
    assert_eq!(report_b.skipped_reparse_points, 1);
    assert_eq!(report_b.removed_files, 3);
    assert!(!normal_file.exists());
    assert!(!draft_b.exists());
    assert!(!outbox_b.exists());
    assert!(
        sentinel_b.exists(),
        "sentinel behind child junction must survive"
    );

    let _ = std::fs::remove_dir(&child_junc);
    let _ = std::fs::remove_dir_all(&root_b);

    // (c) Junction at parent bucket `blobs/` rejects with PathRejected, preserves external
    //     `<acct>/sentinel.txt`, and still purges real sibling draft_blobs/ and outbox_blobs/.
    let root_c = unique_temp_dir("acct-blobs-junc-parent");
    let app_root_c = root_c.join("m41-mail");
    let paths_c = AppPaths::from_root(&app_root_c);
    std::fs::create_dir_all(&app_root_c).expect("create app root c");

    let acct_c = AccountId::new_v7();
    let external_blobs = root_c.join("external-blobs-bucket");
    let external_acct_dir = external_blobs.join(acct_c.as_str());
    std::fs::create_dir_all(&external_acct_dir).expect("create external bucket");
    let sentinel_c = external_acct_dir.join("sentinel.txt");
    std::fs::write(&sentinel_c, b"keep-parent-bucket").expect("write sentinel c");

    create_junction(&paths_c.blobs_dir(), &external_blobs);
    assert!(is_reparse_point(&paths_c.blobs_dir()).expect("check parent junction"));

    let draft_c = paths_c.draft_blobs_dir().join(acct_c.as_str());
    let outbox_c = paths_c.outbox_blobs_dir().join(acct_c.as_str());
    std::fs::create_dir_all(&draft_c).expect("create draft c");
    std::fs::create_dir_all(&outbox_c).expect("create outbox c");
    std::fs::write(draft_c.join("d.eml"), b"d").expect("write draft c");
    std::fs::write(outbox_c.join("o.eml"), b"o").expect("write outbox c");

    let err_c = paths_c
        .purge_account_blobs(&acct_c)
        .expect_err("junction at blobs/ parent must return PathRejected");
    assert_eq!(
        err_c,
        CoreError::PathRejected {
            op: "purge_account_blobs",
            reason: "reparse_point",
        }
    );
    assert!(
        sentinel_c.exists(),
        "sentinel behind blobs/ junction must survive"
    );
    assert!(
        !draft_c.exists(),
        "real sibling draft_blobs/<id> must still be purged"
    );
    assert!(
        !outbox_c.exists(),
        "real sibling outbox_blobs/<id> must still be purged"
    );

    let _ = std::fs::remove_dir(paths_c.blobs_dir());
    let _ = std::fs::remove_dir_all(&root_c);

    // (d) Junction at `self.root` rejects with PathRejected and preserves external `blobs/<acct>/sentinel.txt`.
    let root_d = unique_temp_dir("acct-blobs-junc-approot");
    let external_root = root_d.join("external-app-root");
    let acct_d = AccountId::new_v7();
    let sentinel_d_dir = external_root.join("blobs").join(acct_d.as_str());
    std::fs::create_dir_all(&sentinel_d_dir).expect("create external root blobs");
    let sentinel_d = sentinel_d_dir.join("sentinel.txt");
    std::fs::write(&sentinel_d, b"keep-app-root").expect("write sentinel d");

    let junc_root = root_d.join("m41-mail");
    create_junction(&junc_root, &external_root);
    let paths_d = AppPaths::from_root(&junc_root);
    let err_d = paths_d
        .purge_account_blobs(&acct_d)
        .expect_err("junction at self.root must return PathRejected");
    assert_eq!(
        err_d,
        CoreError::PathRejected {
            op: "purge_account_blobs",
            reason: "reparse_point",
        }
    );
    assert!(
        sentinel_d.exists(),
        "sentinel behind root junction must survive"
    );

    let _ = std::fs::remove_dir(&junc_root);
    let _ = std::fs::remove_dir_all(&root_d);
}

#[test]
fn purge_account_blobs_records_skipped_locked_for_locked_nested_dirs_and_purges_siblings() {
    use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;

    let root = unique_temp_dir("acct-blobs-locked-subdir");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let acct = AccountId::new_v7();
    let blobs_acct = paths.blobs_dir().join(acct.as_str());
    let locked_remove_dir = blobs_acct.join("locked_empty_subdir");
    let locked_read_dir = blobs_acct.join("locked_unreadable_subdir");
    let unlocked_sibling = blobs_acct.join("sibling.eml");
    std::fs::create_dir_all(&locked_remove_dir).expect("create locked_empty_subdir");
    std::fs::create_dir_all(&locked_read_dir).expect("create locked_unreadable_subdir");
    std::fs::write(locked_read_dir.join("child.eml"), b"inside").expect("write child blob");
    std::fs::write(&unlocked_sibling, b"removable").expect("write sibling");

    let draft_acct = paths.draft_blobs_dir().join(acct.as_str());
    std::fs::create_dir_all(&draft_acct).expect("create draft dir");
    std::fs::write(draft_acct.join("d.eml"), b"draft").expect("write draft");

    // Hold FILE_SHARE_READ (no FILE_SHARE_DELETE) on empty subdir: read_dir succeeds, remove_dir hits SHARING_VIOLATION.
    let remove_lock_handle = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .share_mode(1)
        .open(&locked_remove_dir)
        .expect("open directory handle blocking delete");

    // Hold FILE_SHARE_DELETE only on non-empty subdir: read_dir hits SHARING_VIOLATION while remove_dir hits ERROR_DIR_NOT_EMPTY.
    let read_lock_handle = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .share_mode(4)
        .open(&locked_read_dir)
        .expect("open directory handle blocking read_dir");

    let report = paths
        .purge_account_blobs(&acct)
        .expect("locked nested directories are tolerated");
    assert_eq!(
        report.skipped_locked, 2,
        "expected exactly 1 locked remove_dir + 1 locked read_dir, got {}",
        report.skipped_locked
    );
    assert!(
        !unlocked_sibling.exists(),
        "unlocked sibling blob must be purged"
    );
    assert!(
        !draft_acct.exists(),
        "unlocked sibling draft_blobs dir must be purged"
    );
    assert!(locked_remove_dir.exists());
    assert!(locked_read_dir.join("child.eml").exists());

    drop(remove_lock_handle);
    drop(read_lock_handle);
    let cleanup_report = paths
        .purge_account_blobs(&acct)
        .expect("unlocked dirs purge cleanly");
    assert_eq!(cleanup_report.skipped_locked, 0);
    assert!(!blobs_acct.exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn outbox_blobs_write_read_gc_keep_referenced_and_purge_per_item() {
    let root = unique_temp_dir("outbox-blobs");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let acct = AccountId::new_v7();
    let keep = OutboxId::new_v7();
    let drop = OutboxId::new_v7();
    let attachment = AttachmentId::new_v7();

    let eml_path = paths
        .write_outbox_eml_atomic(&acct, &keep, b"Subject: keep")
        .expect("write eml");
    paths
        .write_outbox_attachment_atomic(&acct, &keep, &attachment, b"attachment")
        .expect("write attachment");
    paths
        .write_outbox_eml_atomic(&acct, &drop, b"Subject: drop")
        .expect("write drop eml");
    let leftover_part = eml_path.with_extension("eml.part");
    std::fs::write(&leftover_part, b"partial").expect("write part");

    assert_eq!(
        paths
            .read_outbox_eml_verified(&acct, &keep)
            .expect("read eml"),
        Some(b"Subject: keep".to_vec())
    );
    assert_eq!(
        paths
            .read_outbox_attachment_verified(&acct, &keep, &attachment)
            .expect("read attachment"),
        Some(b"attachment".to_vec())
    );
    assert!(paths.outbox_eml_exists(&acct, &keep));

    let mut referenced = HashSet::new();
    referenced.insert((acct.as_str().to_owned(), keep.as_str().to_owned()));
    let report = paths
        .gc_orphan_outbox_blobs(&referenced)
        .expect("outbox gc");
    assert!(report.removed_files >= 1);
    assert!(paths.outbox_blob_dir(&acct, &keep).exists());
    assert!(!paths.outbox_blob_dir(&acct, &drop).exists());
    assert!(!leftover_part.exists(), "kept dirs still sweep .part files");

    let purge = paths
        .purge_outbox_blobs(&acct, &keep)
        .expect("purge outbox item");
    assert!(purge.removed_files >= 2);
    assert!(!paths.outbox_blob_dir(&acct, &keep).exists());

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn resolve_default_returns_absolute_m41_mail_layout() {
    let paths = AppPaths::resolve_default().expect("resolve default app paths");
    let root = paths.root();
    assert!(
        root.is_absolute(),
        "resolved root must be absolute: {}",
        root.display()
    );
    assert_eq!(root.file_name().and_then(|n| n.to_str()), Some("m41-mail"));
    assert_eq!(paths.db_path(), root.join("m41.db"));
    assert_eq!(paths.blobs_dir(), root.join("blobs"));
    assert_eq!(paths.draft_blobs_dir(), root.join("draft_blobs"));
    assert_eq!(paths.outbox_blobs_dir(), root.join("outbox_blobs"));
    assert_eq!(paths.tmp_dir(), root.join("tmp"));
    assert_eq!(paths.logs_dir(), root.join("logs"));
}

#[test]
fn gc_orphan_blobs_preserves_referenced_bin_and_sweeps_orphans_and_part_files() {
    use std::collections::HashSet;

    use crate::domain::MessageId;

    let root = unique_temp_dir("gc-blobs-preserve");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let acct = AccountId::new_v7();
    let msg_keep = MessageId::new_v7();
    let msg_drop = MessageId::new_v7();

    let kept_path = paths
        .write_blob_atomic(&acct, &msg_keep, "keep-uuid", b"valid-png")
        .expect("write kept blob");
    let orphan_bin = paths
        .write_blob_atomic(&acct, &msg_keep, "orphan-uuid", b"orphan-data")
        .expect("write orphan blob");
    let orphan_other_msg = paths
        .write_blob_atomic(&acct, &msg_drop, "other-uuid", b"other-orphan")
        .expect("write other orphan");
    let leftover_part = kept_path.with_extension("part");
    std::fs::write(&leftover_part, b"partial-write").expect("write part");

    let mut referenced = HashSet::new();
    referenced.insert((
        acct.as_str().to_owned(),
        msg_keep.as_str().to_owned(),
        String::from("keep-uuid"),
    ));

    let report = paths
        .gc_orphan_blobs(&referenced)
        .expect("gc_orphan_blobs succeeds");
    assert_eq!(report.removed_files, 3);
    assert!(kept_path.exists(), "referenced .bin blob must be preserved");
    assert_eq!(std::fs::read(&kept_path).expect("read kept"), b"valid-png");
    assert!(!orphan_bin.exists(), "unreferenced .bin must be removed");
    assert!(
        !orphan_other_msg.exists(),
        "orphan dir .bin must be removed"
    );
    assert!(
        !leftover_part.exists(),
        "leftover .part file must be removed"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn write_blob_atomic_and_gc_orphan_blobs_enforce_traversal_junction_and_lock_guards() {
    use std::collections::HashSet;

    use crate::domain::MessageId;

    let root = unique_temp_dir("gc-blobs-guards");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let acct = AccountId::new_v7();
    let msg = MessageId::new_v7();

    // 1. Path-traversal and empty blob_uuid rejection.
    for bad_uuid in ["", "../evil", "a/b", r"a\b", "bad..id"] {
        let err = paths
            .write_blob_atomic(&acct, &msg, bad_uuid, b"data")
            .expect_err("invalid blob_uuid must be rejected");
        assert!(
            matches!(
                err,
                CoreError::PathRejected {
                    op: "write_blob_atomic",
                    reason: "invalid_blob_uuid"
                }
            ),
            "expected PathRejected for {bad_uuid:?}, got {err:?}"
        );
    }

    // 2. NTFS junction under blobs/ is rejected by write_blob_atomic and skipped by gc_orphan_blobs.
    let external_target = root.join("external-target");
    std::fs::create_dir_all(&external_target).expect("create external target");
    let sentinel = external_target.join("sentinel.bin");
    std::fs::write(&sentinel, b"must survive").expect("write sentinel");

    let junction_acct = AccountId::new_v7();
    let acct_junction = paths.blobs_dir().join(junction_acct.as_str());
    create_junction(&acct_junction, &external_target);

    let junc_err = paths
        .write_blob_atomic(&junction_acct, &msg, "valid-uuid", b"nope")
        .expect_err("junction account dir must be rejected");
    assert!(
        matches!(junc_err, CoreError::PathRejected { .. }),
        "expected PathRejected error for junction, got {junc_err:?}"
    );

    // 3. Locked orphan .bin file is skipped cleanly by gc_orphan_blobs without aborting.
    let locked_orphan = paths
        .write_blob_atomic(&acct, &msg, "locked-orphan", b"locked")
        .expect("write locked orphan");
    let removable_orphan = paths
        .write_blob_atomic(&acct, &msg, "removable-orphan", b"bye")
        .expect("write removable orphan");
    let locked_handle = OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&locked_orphan)
        .expect("lock orphan file");

    let report = paths
        .gc_orphan_blobs(&HashSet::new())
        .expect("gc_orphan_blobs must skip locked files and junctions");
    assert_eq!(report.removed_files, 1);
    assert_eq!(report.skipped_locked, 1);
    assert_eq!(report.skipped_reparse_points, 1);
    assert!(!removable_orphan.exists());
    assert!(locked_orphan.exists());
    assert!(
        sentinel.exists(),
        "external target behind junction must survive"
    );

    drop(locked_handle);
    let _ = std::fs::remove_dir(&acct_junction);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn read_blob_verified_rejects_junctions_and_ads_colon() {
    use crate::domain::MessageId;

    let root = unique_temp_dir("read-blob-verified-junction");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let acct = AccountId::new_v7();
    let msg = MessageId::new_v7();

    // Reject Windows NTFS Alternate Data Stream `:` in blob_uuid on both write and read.
    let ads_read_err = paths
        .read_blob_verified(&acct, &msg, "good:Zone.Identifier")
        .expect_err("colon in blob_uuid must be rejected on read");
    assert!(matches!(
        ads_read_err,
        CoreError::PathRejected {
            op: "read_blob_verified",
            reason: "invalid_blob_uuid"
        }
    ));
    let ads_write_err = paths
        .write_blob_atomic(&acct, &msg, "good:Zone.Identifier", b"x")
        .expect_err("colon in blob_uuid must be rejected on write");
    assert!(matches!(
        ads_write_err,
        CoreError::PathRejected {
            op: "write_blob_atomic",
            reason: "invalid_blob_uuid"
        }
    ));

    // Reject NTFS junction in account blobs directory.
    let external_target = root.join("external-target");
    std::fs::create_dir_all(external_target.join(msg.as_str())).expect("create external target");
    std::fs::write(
        external_target.join(msg.as_str()).join("valid-uuid.bin"),
        b"secret",
    )
    .expect("write external file");

    let acct_junction = paths.blobs_dir().join(acct.as_str());
    create_junction(&acct_junction, &external_target);

    let junc_err = paths
        .read_blob_verified(&acct, &msg, "valid-uuid")
        .expect_err("junction dir must be rejected on read");
    assert!(matches!(
        junc_err,
        CoreError::PathRejected {
            op: "read_blob_verified",
            ..
        }
    ));

    let _ = std::fs::remove_dir(&acct_junction);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn write_tmp_html_snapshot_writes_uuid_html_and_rejects_junction() {
    let root = unique_temp_dir("tmp-html-snapshot");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let html = "<!DOCTYPE html><html><body>Hello</body></html>";
    let snapshot_path = paths
        .write_tmp_html_snapshot(html)
        .expect("write tmp html snapshot");
    assert_eq!(snapshot_path.parent(), Some(paths.tmp_dir().as_path()));
    assert_eq!(
        snapshot_path.extension().and_then(|e| e.to_str()),
        Some("html")
    );
    let stem = snapshot_path
        .file_stem()
        .and_then(|s| s.to_str())
        .expect("uuid stem");
    assert!(
        uuid::Uuid::parse_str(stem).is_ok(),
        "snapshot filename stem must be UUIDv4, got {stem}"
    );
    assert_eq!(
        std::fs::read_to_string(&snapshot_path).expect("read snapshot"),
        html
    );

    // Replace `tmp/` with an NTFS junction and verify rejection.
    std::fs::remove_dir_all(paths.tmp_dir()).expect("remove real tmp");
    let external = root.join("external-tmp");
    std::fs::create_dir_all(&external).expect("create external");
    create_junction(&paths.tmp_dir(), &external);

    let err = paths
        .write_tmp_html_snapshot(html)
        .expect_err("junction tmp/ must be rejected");
    assert!(matches!(
        err,
        CoreError::PathRejected {
            op: "write_tmp_html_snapshot",
            reason: "reparse_point"
        }
    ));
    assert!(
        std::fs::read_dir(&external)
            .expect("read external")
            .next()
            .is_none(),
        "external target behind junction must remain untouched"
    );

    let _ = std::fs::remove_dir(paths.tmp_dir());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn export_tmp_open_attachment_writes_motw_cleans_up_fail_closed_and_rejects_junction() {
    let root = unique_temp_dir("tmp-open-motw");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let payload = b"%PDF-1.7 test attachment bytes";
    for bad_name in ["", ".", "report.pdf.", "report.pdf ", "CON", "NUL.txt"] {
        let err = paths
            .export_tmp_open_attachment(bad_name, payload)
            .expect_err("unsanitized/reserved attachment name must be rejected");
        assert!(
            matches!(
                err,
                CoreError::PathRejected {
                    op: "export_tmp_open_attachment",
                    reason: "invalid_attachment_filename"
                }
            ),
            "expected PathRejected for {bad_name:?}, got {err:?}"
        );
    }

    let staged = paths
        .export_tmp_open_attachment("report.pdf", payload)
        .expect("export safe attachment");
    assert_eq!(
        staged.file_name().and_then(|n| n.to_str()),
        Some("report.pdf")
    );
    let session_dir = staged.parent().expect("uuidv4 parent dir");
    assert_eq!(session_dir.parent(), Some(paths.tmp_open_dir().as_path()));
    let dir_name = session_dir
        .file_name()
        .and_then(|n| n.to_str())
        .expect("uuidv4 dir name");
    assert!(
        uuid::Uuid::parse_str(dir_name).is_ok(),
        "staging dir must be UUIDv4, got {dir_name}"
    );
    assert_eq!(std::fs::read(&staged).expect("read staged"), payload);

    // Verify NTFS Mark-of-the-Web Alternate Data Stream `:Zone.Identifier`.
    let mut ads = staged.as_os_str().to_os_string();
    ads.push(":Zone.Identifier");
    let ads_content =
        std::fs::read_to_string(std::path::PathBuf::from(ads)).expect("read :Zone.Identifier ADS");
    assert_eq!(ads_content, "[ZoneTransfer]\r\nZoneId=3\r\n");

    // Simulate ADS write failure -> fail-closed: error returned, staged file & UUIDv4 dir removed.
    let before_entries: usize = std::fs::read_dir(paths.tmp_open_dir())
        .expect("read tmp/open")
        .count();
    let fail_err = paths
        .export_tmp_open_attachment_with_motw("fail.pdf", payload, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "simulated non-NTFS volume",
            ))
        })
        .expect_err("ADS failure must fail closed");
    assert!(matches!(
        fail_err,
        CoreError::Io {
            op: "export_tmp_open_attachment_motw",
            ..
        }
    ));
    let after_entries: usize = std::fs::read_dir(paths.tmp_open_dir())
        .expect("read tmp/open after failure")
        .count();
    assert_eq!(
        before_entries, after_entries,
        "fail-closed ADS failure must delete staged file and UUIDv4 directory"
    );

    // Replace `tmp/open/` with an NTFS junction -> must reject with PathRejected.
    std::fs::remove_dir_all(paths.tmp_open_dir()).expect("remove real tmp/open");
    let external = root.join("external-open");
    std::fs::create_dir_all(&external).expect("create external");
    create_junction(&paths.tmp_open_dir(), &external);

    let junc_err = paths
        .export_tmp_open_attachment("report.pdf", payload)
        .expect_err("junction tmp/open must be rejected");
    assert!(matches!(
        junc_err,
        CoreError::PathRejected {
            op: "export_tmp_open_attachment",
            reason: "reparse_point"
        }
    ));
    assert!(
        std::fs::read_dir(&external)
            .expect("read external")
            .next()
            .is_none(),
        "external target behind junction must remain untouched"
    );

    let _ = std::fs::remove_dir(paths.tmp_open_dir());
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn save_attachment_to_path_writes_motw_and_succeeds_best_effort_on_ads_error() {
    let root = unique_temp_dir("save-att-motw");
    std::fs::create_dir_all(&root).expect("create root");

    let dest_ntfs = root.join("setup.exe");
    AppPaths::save_attachment_to_path(&dest_ntfs, b"MZ-test-binary").expect("save ntfs");
    assert_eq!(
        std::fs::read(&dest_ntfs).expect("read saved"),
        b"MZ-test-binary"
    );
    let mut ads = dest_ntfs.as_os_str().to_os_string();
    ads.push(":Zone.Identifier");
    assert_eq!(
        std::fs::read_to_string(std::path::PathBuf::from(ads)).expect("read ads"),
        "[ZoneTransfer]\r\nZoneId=3\r\n"
    );

    // Best-effort: succeeds even if ADS write fails (e.g. FAT32/exFAT).
    let dest_fat = root.join("archive.zip");
    AppPaths::save_attachment_to_path_with_motw(&dest_fat, b"PK-zip", |_| {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "non-NTFS volume",
        ))
    })
    .expect("save must succeed best-effort when MotW ADS fails");
    assert_eq!(std::fs::read(&dest_fat).expect("read fat"), b"PK-zip");

    // Atomic overwrite replaces existing file and leaves no `.part` temp files behind.
    AppPaths::save_attachment_to_path(&dest_ntfs, b"MZ-updated-binary")
        .expect("atomic overwrite ntfs");
    assert_eq!(
        std::fs::read(&dest_ntfs).expect("read overwritten"),
        b"MZ-updated-binary"
    );
    let leftover_parts: Vec<_> = std::fs::read_dir(&root)
        .expect("read root")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
        .collect();
    assert!(
        leftover_parts.is_empty(),
        "no sibling .part temp files should remain after save"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn draft_blob_copy_commit_sweep_read_purge_and_orphan_gc() {
    let root = unique_temp_dir("draft-blobs");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let account = AccountId::new_v7();
    let draft = DraftId::new_v7();
    let attachment = AttachmentId::new_v7();

    let written = paths
        .write_draft_blob_atomic(&account, &draft, &attachment, b"draft-bytes")
        .expect("write draft blob");
    assert!(written.exists());
    assert!(paths.draft_blob_exists(&account, &draft, &attachment));
    assert_eq!(
        paths
            .read_draft_blob_verified(&account, &draft, &attachment)
            .expect("read draft blob")
            .as_deref(),
        Some(b"draft-bytes".as_slice())
    );

    let source = root.join("picked.pdf");
    std::fs::write(&source, b"picked-file-bytes").expect("write source");
    let attachment_2 = AttachmentId::new_v7();
    let (copied, size) = paths
        .copy_draft_blob_from_path(&account, &draft, &attachment_2, &source)
        .expect("copy picked file");
    assert_eq!(size, 17);
    assert!(copied.exists());

    // Orphan GC keeps only the referenced pair and removes `.part` leftovers.
    let referenced = HashSet::from([(
        account.as_str().to_owned(),
        draft.as_str().to_owned(),
        attachment.as_str().to_owned(),
    )]);
    let orphan_dir = paths.draft_blob_dir(&account, &DraftId::new_v7());
    std::fs::create_dir_all(&orphan_dir).expect("orphan draft dir");
    std::fs::write(orphan_dir.join("leftover.part"), b"part").expect("part file");
    let report = paths.gc_orphan_draft_blobs(&referenced).expect("gc");
    assert!(
        report.removed_files >= 2,
        "expected orphan draft files removed"
    );
    assert!(paths.draft_blob_exists(&account, &draft, &attachment));
    assert!(!paths.draft_blob_exists(&account, &draft, &attachment_2));
    assert!(!orphan_dir.exists());

    let purge = paths
        .purge_draft_blobs(&account, &draft)
        .expect("purge draft blobs");
    assert!(purge.removed_files >= 1);
    assert!(!paths.draft_blob_exists(&account, &draft, &attachment));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn purge_draft_blobs_treats_missing_account_directory_as_success() {
    let root = unique_temp_dir("purge-draft-missing-account");
    let paths = AppPaths::from_root(root.join("m41-mail"));
    paths.ensure_protected_dirs().expect("ensure dirs");

    let account = AccountId::new_v7();
    let draft = DraftId::new_v7();
    let account_dir = paths.draft_blobs_dir().join(account.as_str());
    std::fs::create_dir_all(&account_dir).expect("create account dir");
    std::fs::remove_dir(&account_dir).expect("remove account dir");

    let report = paths
        .purge_draft_blobs(&account, &draft)
        .expect("missing account dir must succeed");
    assert_eq!(report, PurgeReport::default());

    let _ = std::fs::remove_dir_all(&root);
}
