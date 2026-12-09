use std::fs::{File, OpenOptions};
use std::os::windows::fs::OpenOptionsExt;

use rusqlite::Connection as SyncConnection;

use super::{insert_test_account, temp_paths};
use crate::domain::{
    AccountId, EnvelopeFromMode, ProviderKind, SenderIdentityId, SyncInterval, TlsMode,
};
use crate::error::{CoreError, StorageErrorKind};
use crate::store::{
    LATEST_SCHEMA_VERSION, MIGRATION_0001_INIT, MIGRATION_0002_MAILBOX_SYNC,
    MIGRATION_0003_PENDING_OPS, MIGRATION_0004_MESSAGES_FTS, MIGRATION_0005_LOCAL_DRAFTS,
    MIGRATION_0006_OUTBOX_ITEMS, MIGRATION_0007_SENT_EXPUNGE_TOMBSTONES,
    MIGRATION_0008_EXPUNGE_TOMBSTONES, SqliteStore, apply_migrations, load_snapshot_sync,
};

#[tokio::test]
async fn clean_v1_boot_sets_wal_pragmas_tables_and_default_settings() {
    let (root, paths) = temp_paths("clean-v1");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");

    let pragmas = store
        .read_pool()
        .read("verify_pragmas", |conn| {
            let journal_mode: String = conn.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?;
            let fk: i64 = conn.query_row("PRAGMA foreign_keys;", [], |r| r.get(0))?;
            let user_version: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
            let query_only: i64 = conn.query_row("PRAGMA query_only;", [], |r| r.get(0))?;
            let mut tables_stmt = conn.prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )?;
            let tables = tables_stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((journal_mode, fk, user_version, query_only, tables))
        })
        .await
        .expect("query pragmas");

    assert_eq!(pragmas.0.to_ascii_lowercase(), "wal");
    assert_eq!(pragmas.1, 1);
    assert_eq!(pragmas.2, LATEST_SCHEMA_VERSION);
    assert_eq!(pragmas.3, 1);
    assert_eq!(
        pragmas.4,
        vec![
            "accounts",
            "app_settings",
            "attachments",
            "expunge_tombstones",
            "folder_mappings",
            "local_drafts",
            "message_bodies",
            "messages",
            "messages_fts",
            "messages_fts_config",
            "messages_fts_content",
            "messages_fts_data",
            "messages_fts_docsize",
            "messages_fts_idx",
            "outbox_items",
            "pending_ops",
            "remote_folders",
            "sender_identities",
            "threads",
        ]
    );

    let writer_pragmas = store
        .writer
        .call(|conn| {
            let sync_mode: i64 = conn.query_row("PRAGMA synchronous;", [], |r| r.get(0))?;
            let limit: i64 = conn.query_row("PRAGMA journal_size_limit;", [], |r| r.get(0))?;
            let autockpt: i64 = conn.query_row("PRAGMA wal_autocheckpoint;", [], |r| r.get(0))?;
            Ok::<_, rusqlite::Error>((sync_mode, limit, autockpt))
        })
        .await
        .expect("read writer pragmas");
    assert_eq!(writer_pragmas.0, 2); // FULL
    assert_eq!(writer_pragmas.1, 67_108_864);
    assert_eq!(writer_pragmas.2, 1000);

    let snapshot = store.load_snapshot().await.expect("load snapshot");
    assert!(snapshot.settings.global_notifications_enabled);
    assert!(snapshot.settings.default_account_id.is_none());
    assert!(snapshot.accounts.is_empty());

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn v4_to_latest_creates_local_drafts_backup_indexes_and_fk_semantics() {
    let (root, paths) = temp_paths("v4-to-v5");
    paths.ensure_protected_dirs().expect("dirs");

    let acct = AccountId::new_v7();
    let thread = crate::domain::ThreadId::new_v7();
    let identity = SenderIdentityId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v4 db");
        conn.execute_batch("PRAGMA foreign_keys = ON;").expect("fk");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch(MIGRATION_0002_MAILBOX_SYNC).expect("v2");
        conn.execute_batch(MIGRATION_0003_PENDING_OPS).expect("v3");
        conn.execute_batch(MIGRATION_0004_MESSAGES_FTS).expect("v4");
        conn.execute_batch("PRAGMA user_version = 4;")
            .expect("ver 4");

        insert_test_account(&conn, acct.as_str()).expect("account");
        conn.execute(
            "INSERT INTO sender_identities (
                identity_id, account_id, display_name, email_address, is_default,
                created_at, created_at_ms
             ) VALUES (?1, ?2, 'Work', 'work@example.test', 1,
                       '2026-12-01T00:00:00Z', 1000)",
            rusqlite::params![identity.as_str(), acct.as_str()],
        )
        .expect("identity");
        conn.execute(
            "INSERT INTO threads (
                thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                is_unread, is_starred, message_count, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, 'Thread', '', '2026-12-01T00:00:00Z', 1000, 0, 0, 0, 1000, 1000)",
            rusqlite::params![thread.as_str(), acct.as_str()],
        )
        .expect("thread");
    }

    let store = SqliteStore::open(paths.clone())
        .await
        .expect("migrate to latest");
    assert!(
        paths.db_backup_path().exists(),
        "v4 -> latest migration must create a pre-migration backup"
    );

    let (version, indexes): (u32, Vec<String>) = store
        .read_pool()
        .read("check_v5_schema", |conn| {
            let ver: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
            let mut stmt = conn.prepare(
                "SELECT name FROM sqlite_master \
                 WHERE type = 'index' AND tbl_name = 'local_drafts' ORDER BY name",
            )?;
            let indexes = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok((ver, indexes))
        })
        .await
        .expect("check latest schema");
    assert_eq!(version, LATEST_SCHEMA_VERSION);
    assert!(
        indexes
            .iter()
            .any(|name| name == "idx_local_drafts_quick_reply_thread"),
        "partial QuickReply unique index must exist: {indexes:?}"
    );

    let acct_str = acct.as_str().to_owned();
    let thread_str = thread.as_str().to_owned();
    let identity_str = identity.as_str().to_owned();
    store
        .write_immediate("seed_local_draft", move |conn| {
            conn.execute(
                "INSERT INTO local_drafts (
                    draft_id, account_id, thread_id, draft_kind, sender_identity_id,
                    subject, body_text, updated_at, updated_at_ms
                 ) VALUES (
                    '00000000-0000-7000-8000-000000000001', ?1, ?2, 'Composer', ?3,
                    'Draft', 'Body', '2026-12-01T00:00:00Z', 1000
                 )",
                rusqlite::params![acct_str, thread_str, identity_str],
            )?;
            Ok(())
        })
        .await
        .expect("insert draft");

    // The partial unique index permits only one QuickReply per account+thread.
    let acct_for_quick = acct.as_str().to_owned();
    let thread_for_quick = thread.as_str().to_owned();
    store
        .write_immediate("seed_quick_reply", move |conn| {
            conn.execute(
                "INSERT INTO local_drafts (
                    draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms
                 ) VALUES (
                    '00000000-0000-7000-8000-000000000002', ?1, ?2, 'QuickReply',
                    '2026-12-01T00:00:00Z', 1000
                 )",
                rusqlite::params![acct_for_quick, thread_for_quick],
            )?;
            Ok(())
        })
        .await
        .expect("insert quick reply");
    let duplicate = store
        .write_immediate("duplicate_quick_reply", {
            let acct = acct.as_str().to_owned();
            let thread = thread.as_str().to_owned();
            move |conn| {
                conn.execute(
                    "INSERT INTO local_drafts (
                        draft_id, account_id, thread_id, draft_kind, updated_at, updated_at_ms
                     ) VALUES (
                        '00000000-0000-7000-8000-000000000003', ?1, ?2, 'QuickReply',
                        '2026-12-01T00:00:01Z', 1001
                     )",
                    rusqlite::params![acct, thread],
                )?;
                Ok(())
            }
        })
        .await;
    assert!(duplicate.is_err(), "duplicate QuickReply must be rejected");

    // Deleting the thread detaches the draft (`ON DELETE SET NULL`), never cascades.
    store
        .write_immediate("delete_thread", move |conn| {
            conn.execute(
                "DELETE FROM threads WHERE thread_id = ?1",
                rusqlite::params![thread.as_str()],
            )
        })
        .await
        .expect("delete thread");
    let detached_thread: Option<String> = store
        .read_pool()
        .read("check_detached", |conn| {
            conn.query_row(
                "SELECT thread_id FROM local_drafts \
                 WHERE draft_id = '00000000-0000-7000-8000-000000000001'",
                [],
                |row| row.get(0),
            )
        })
        .await
        .expect("check detached");
    assert!(detached_thread.is_none());

    // Deleting the account still cascades its live drafts.
    store
        .write_immediate("delete_account", move |conn| {
            conn.execute(
                "DELETE FROM accounts WHERE account_id = ?1",
                rusqlite::params![acct.as_str()],
            )
        })
        .await
        .expect("delete account");
    let remaining: i64 = store
        .read_pool()
        .read("count_drafts", |conn| {
            conn.query_row("SELECT COUNT(*) FROM local_drafts", [], |row| row.get(0))
        })
        .await
        .expect("count drafts");
    assert_eq!(remaining, 0);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn v5_to_v6_adds_outbox_items_and_rebuilds_pending_ops() {
    let (root, paths) = temp_paths("v5-to-v6");
    paths.ensure_protected_dirs().expect("dirs");

    let acct = AccountId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v5 db");
        conn.execute_batch("PRAGMA foreign_keys = ON;").expect("fk");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch(MIGRATION_0002_MAILBOX_SYNC).expect("v2");
        conn.execute_batch(MIGRATION_0003_PENDING_OPS).expect("v3");
        conn.execute_batch(MIGRATION_0004_MESSAGES_FTS).expect("v4");
        conn.execute_batch(MIGRATION_0005_LOCAL_DRAFTS).expect("v5");
        conn.execute_batch("PRAGMA user_version = 5;")
            .expect("ver 5");

        insert_test_account(&conn, acct.as_str()).expect("account");
        conn.execute(
            "INSERT INTO threads (
                thread_id, account_id, subject, snippet, latest_message_at, latest_message_at_ms,
                is_unread, is_starred, message_count, created_at_ms, updated_at_ms
             ) VALUES (
                '00000000-0000-7000-8000-000000000322', ?1, '', '', '2026-12-01T00:00:00Z',
                1000, 0, 0, 1, 1000, 1000
             )",
            rusqlite::params![acct.as_str()],
        )
        .expect("thread");
        conn.execute(
            "INSERT INTO messages (
                message_id, account_id, thread_id, standard_folder, remote_folder_name,
                uidvalidity, uid, rfc_message_id, in_reply_to, references_json,
                from_name, from_address, to_json, cc_json, delivered_to, reply_to,
                subject, snippet, received_at, received_at_ms, size_bytes,
                is_unread, is_starred, has_attachments, body_state, bodystructure_json,
                created_at_ms, updated_at_ms
             ) VALUES (
                '00000000-0000-7000-8000-000000000321', ?1,
                '00000000-0000-7000-8000-000000000322', 'inbox', 'INBOX',
                100, 1, 'keep@example.test', NULL, '[]',
                'Alice', 'alice@example.test', '[]', '[]', NULL, NULL,
                'Subject', '', '2026-12-01T00:00:00Z', 1000, 32,
                0, 0, 0, 'Cached', NULL, 1000, 1000
             )",
            rusqlite::params![acct.as_str()],
        )
        .expect("message");
        conn.execute(
            "INSERT INTO pending_ops (
                op_seq, account_id, message_id, rfc_message_id, op_type, payload, created_at_ms
             ) VALUES (
                41, ?1, '00000000-0000-7000-8000-000000000321',
                'keep@example.test', 'set_read', 'true', 1000
             )",
            rusqlite::params![acct.as_str()],
        )
        .expect("pending op");
    }

    let store = SqliteStore::open(paths.clone()).await.expect("migrate v6");
    assert!(paths.db_backup_path().exists());

    let (version, outbox_columns, pending_columns): (u32, Vec<String>, Vec<String>) = store
        .read_pool()
        .read("check_v6_schema", |conn| {
            let ver: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
            let outbox_columns = table_columns(conn, "outbox_items")?;
            let pending_columns = table_columns(conn, "pending_ops")?;
            Ok((ver, outbox_columns, pending_columns))
        })
        .await
        .expect("check v6 schema");
    assert_eq!(version, LATEST_SCHEMA_VERSION);
    assert!(outbox_columns.contains(&String::from("eml_blob_path")));
    assert!(outbox_columns.contains(&String::from("rfc_message_id")));
    assert!(pending_columns.contains(&String::from("outbox_id")));

    let preserved: (i64, Option<String>, Option<String>, String, i64) = store
        .read_pool()
        .read("check_preserved_pending", |conn| {
            conn.query_row(
                "SELECT op_seq, message_id, rfc_message_id, payload, created_at_ms \
                 FROM pending_ops WHERE op_type = 'set_read'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
        })
        .await
        .expect("preserved op");
    assert_eq!(preserved.0, 41);
    assert_eq!(
        preserved.1.as_deref(),
        Some("00000000-0000-7000-8000-000000000321")
    );
    assert_eq!(preserved.2.as_deref(), Some("keep@example.test"));
    assert_eq!(preserved.3, "true");
    assert_eq!(preserved.4, 1000);

    let (pending_indexes, outbox_indexes): (Vec<String>, Vec<String>) = store
        .read_pool()
        .read("check_v6_indexes", |conn| {
            Ok((
                table_indexes(conn, "pending_ops")?,
                table_indexes(conn, "outbox_items")?,
            ))
        })
        .await
        .expect("check v6 indexes");
    for index in [
        "idx_pending_ops_account_seq",
        "idx_pending_ops_message",
        "idx_pending_ops_outbox",
    ] {
        assert!(
            pending_indexes.iter().any(|name| name == index),
            "missing recreated index {index}: {pending_indexes:?}"
        );
    }
    for index in [
        "idx_outbox_items_account_state",
        "idx_outbox_items_account_message_id",
    ] {
        assert!(
            outbox_indexes.iter().any(|name| name == index),
            "missing outbox index {index}: {outbox_indexes:?}"
        );
    }

    let acct_str = acct.as_str().to_owned();
    store
        .write_immediate("insert_append_op", move |conn| {
            conn.execute(
                "INSERT INTO pending_ops (account_id, rfc_message_id, outbox_id, op_type, payload, created_at_ms) \
                 VALUES (?1, 'sent@example.test', '00000000-0000-7000-8000-000000000001', 'append_to_sent', '', 1001)",
                rusqlite::params![acct_str],
            )
        })
        .await
        .expect("append_to_sent accepted");

    let bad = store
        .write_immediate("insert_bad_op", {
            let acct = acct.as_str().to_owned();
            move |conn| {
                conn.execute(
                    "INSERT INTO pending_ops (account_id, op_type, payload, created_at_ms) \
                     VALUES (?1, 'unknown_op', '', 1002)",
                    rusqlite::params![acct],
                )
            }
        })
        .await;
    assert!(bad.is_err(), "unknown op types must be rejected");

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

fn table_columns(conn: &SyncConnection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table});"))?;
    stmt.query_map([], |row| row.get::<_, String>(1))?.collect()
}

fn table_indexes(conn: &SyncConnection, table: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA index_list({table});"))?;
    stmt.query_map([], |row| row.get::<_, String>(1))?.collect()
}

#[tokio::test]
async fn pre_migration_creates_backup_and_rolls_back_cleanly_on_failure() {
    let (root, paths) = temp_paths("pre-mig");
    paths.ensure_protected_dirs().expect("dirs");

    {
        let conn = SyncConnection::open(paths.db_path()).expect("seed v0 db");
        conn.execute_batch(
            "CREATE TABLE legacy_note (id INTEGER PRIMARY KEY, body TEXT);
             INSERT INTO legacy_note (body) VALUES ('keep-me');
             PRAGMA user_version = 0;",
        )
        .expect("seed v0 schema");
    }
    let pre_bytes = std::fs::read(paths.db_path()).expect("read pre-migration bytes");

    // Verify failure rolls back cleanly without corrupting m41.db.
    {
        let mut conn = SyncConnection::open(paths.db_path()).expect("open for failed mig");
        let err = apply_migrations(
            &mut conn,
            42,
            "CREATE TABLE invalid_ok (id INT); THIS IS INVALID SQL;",
            MIGRATION_0002_MAILBOX_SYNC,
            MIGRATION_0003_PENDING_OPS,
            MIGRATION_0004_MESSAGES_FTS,
            MIGRATION_0005_LOCAL_DRAFTS,
            MIGRATION_0006_OUTBOX_ITEMS,
            MIGRATION_0007_SENT_EXPUNGE_TOMBSTONES,
            MIGRATION_0008_EXPUNGE_TOMBSTONES,
        )
        .expect_err("broken SQL must fail");
        let _ = err;
        let version: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version");
        assert_eq!(version, 0);
        let exists_invalid: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'invalid_ok'",
                [],
                |r| r.get(0),
            )
            .expect("check rollback");
        assert_eq!(exists_invalid, 0);
    }

    // Now run normal v1 open and assert m41.db.bak matches pre-migration bytes.
    let store = SqliteStore::open(paths.clone()).await.expect("migrate v1");
    assert!(paths.db_backup_path().exists(), "m41.db.bak must exist");
    assert_eq!(
        std::fs::read(paths.db_backup_path()).expect("read backup"),
        pre_bytes
    );

    let legacy_preserved: String = store
        .read_pool()
        .read("check_legacy", |conn| {
            conn.query_row("SELECT body FROM legacy_note WHERE id = 1", [], |r| {
                r.get(0)
            })
        })
        .await
        .expect("query legacy table");
    assert_eq!(legacy_preserved, "keep-me");

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn read_pool_rejects_writes_with_read_only_error() {
    let (root, paths) = temp_paths("read-only");
    let store = SqliteStore::open(paths).await.expect("open store");

    let err = store
        .read_pool()
        .read("illegal_insert", |conn| {
            conn.execute(
                "INSERT INTO app_settings (id, global_notifications_enabled, default_account_id, updated_at_ms) VALUES (2, 0, NULL, 1)",
                [],
            )
        })
        .await
        .expect_err("read pool must reject writes");

    assert_eq!(
        err,
        CoreError::Storage {
            op: "illegal_insert",
            kind: StorageErrorKind::ReadOnly
        }
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn read_pool_rolls_back_dangling_transaction_after_closure_error() {
    let (root, paths) = temp_paths("read-pool-rollback");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let acct_str = acct_id.as_str().to_owned();
    store
        .write_immediate("seed_account", move |conn| {
            insert_test_account(conn, &acct_str)
        })
        .await
        .expect("seed account");

    let pool = store.read_pool();
    let err = pool
        .read("dangling_read_txn", |conn| {
            conn.execute_batch("BEGIN DEFERRED;")?;
            let _: i64 = conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))?;
            Err::<(), _>(rusqlite::Error::InvalidQuery)
        })
        .await
        .expect_err("closure error must propagate");
    assert_eq!(
        err,
        CoreError::Storage {
            op: "dangling_read_txn",
            kind: StorageErrorKind::Other(-1),
        }
    );

    let autocommit = pool
        .read("check_autocommit", |conn| Ok(conn.is_autocommit()))
        .await
        .expect("autocommit check succeeds");
    assert!(
        autocommit,
        "returned pooled connection must be back in autocommit mode"
    );

    let snapshot = pool
        .read("post_error_snapshot", load_snapshot_sync)
        .await
        .expect("load_snapshot_sync must succeed on the same ReadPool");
    assert_eq!(snapshot.accounts.len(), 1);
    assert_eq!(snapshot.accounts[0].account_id, acct_id);

    store
        .shutdown()
        .await
        .expect("shutdown succeeds without lingering read lock");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn sender_identities_enforce_single_default_per_account() {
    let (root, paths) = temp_paths("ident-uniq");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7().to_string();
    let id_1 = SenderIdentityId::new_v7().to_string();
    let id_2 = SenderIdentityId::new_v7().to_string();
    let id_3 = SenderIdentityId::new_v7().to_string();

    let acct_clone = acct_id.clone();
    store
        .write_immediate("seed_account_and_default", move |conn| {
            insert_test_account(conn, &acct_clone)?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'One', 'one@example.test', 1, '2026-11-30T00:00:00Z', 1000)",
                rusqlite::params![id_1, acct_clone],
            )?;
            // Non-default second identity is allowed.
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Two', 'two@example.test', 0, '2026-11-30T00:00:00Z', 1001)",
                rusqlite::params![id_2, acct_clone],
            )?;
            Ok(())
        })
        .await
        .expect("seed account + one default");

    let acct_clone2 = acct_id.clone();
    let err = store
        .write_immediate("duplicate_default_identity", move |conn| {
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Dup', 'dup@example.test', 1, '2026-11-30T00:00:00Z', 1002)",
                rusqlite::params![id_3, acct_clone2],
            )?;
            Ok(())
        })
        .await
        .expect_err("second is_default=1 must fail");

    assert_eq!(
        err,
        CoreError::Storage {
            op: "duplicate_default_identity",
            kind: StorageErrorKind::ConstraintViolation
        }
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shutdown_checkpoints_wal_truncate_and_purges_tmp() {
    let (root, paths) = temp_paths("shutdown-ckpt");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct_id = AccountId::new_v7().to_string();

    store
        .write_immediate("write_wal_frame", move |conn| {
            insert_test_account(conn, &acct_id)
        })
        .await
        .expect("insert account");

    let stale = paths.tmp_dir().join("preview.html");
    std::fs::write(&stale, b"<html></html>").expect("write tmp");

    let locked = paths.tmp_dir().join("held.bin");
    let locked_handle = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .read(true)
        .share_mode(0)
        .open(&locked)
        .expect("open locked file");

    store.shutdown().await.expect("shutdown");

    let wal_path = paths.root().join("m41.db-wal");
    if wal_path.exists() {
        assert_eq!(
            std::fs::metadata(&wal_path).expect("wal meta").len(),
            0,
            "WAL must be truncated on shutdown"
        );
    }
    assert!(!stale.exists(), "unlocked tmp file must be deleted");
    assert!(
        locked.exists(),
        "exclusively locked file is skipped cleanly"
    );

    drop(locked_handle);
    let _ = File::open(&locked);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn load_snapshot_decodes_populated_accounts_identities_and_defaults() {
    let (root, paths) = temp_paths("snapshot-populated");
    let store = SqliteStore::open(paths).await.expect("open store");

    let acct_icloud = AccountId::new_v7();
    let acct_fastmail = AccountId::new_v7();
    let acct_gmail = AccountId::new_v7();
    let acct_custom = AccountId::new_v7();
    let id_icloud_custom = SenderIdentityId::new_v7();
    let id_icloud_primary = SenderIdentityId::new_v7();
    let id_fastmail = SenderIdentityId::new_v7();

    let a1 = acct_icloud.to_string();
    let a2 = acct_fastmail.to_string();
    let a3 = acct_gmail.to_string();
    let a4 = acct_custom.to_string();
    let i1 = id_icloud_custom.to_string();
    let i2 = id_icloud_primary.to_string();
    let i3 = id_fastmail.to_string();

    store
        .write_immediate("seed_snapshot_rows", move |conn| {
            let rows = [
                (
                    a1.as_str(),
                    "Personal",
                    "icloud",
                    "imap.mail.me.com",
                    993u16,
                    "implicit_tls",
                    "user@icloud.com",
                    "smtp.mail.me.com",
                    587u16,
                    "required_starttls",
                    "user@icloud.com",
                    1i64,
                    "sender_identity",
                    "1m",
                    1i64,
                    1000i64,
                ),
                (
                    a2.as_str(),
                    "Fast",
                    "fastmail",
                    "imap.fastmail.com",
                    993,
                    "implicit_tls",
                    "fast@fastmail.fm",
                    "smtp.fastmail.com",
                    465,
                    "implicit_tls",
                    "fast@fastmail.fm",
                    0,
                    "smtp_auth_user",
                    "15m",
                    0,
                    2000,
                ),
                (
                    a3.as_str(),
                    "Gmail",
                    "gmail",
                    "imap.gmail.com",
                    993,
                    "implicit_tls",
                    "g@gmail.com",
                    "smtp.gmail.com",
                    587,
                    "required_starttls",
                    "g@gmail.com",
                    1,
                    "sender_identity",
                    "30m",
                    1,
                    3000,
                ),
                (
                    a4.as_str(),
                    "SelfHost",
                    "custom",
                    "mail.custom.test",
                    1993,
                    "required_starttls",
                    "imap_u",
                    "smtp.custom.test",
                    2587,
                    "implicit_tls",
                    "smtp_u",
                    0,
                    "smtp_auth_user",
                    "manual",
                    1,
                    4000,
                ),
            ];

            for r in rows {
                conn.execute(
                    "INSERT INTO accounts (
                        account_id, display_name, provider_kind,
                        imap_host, imap_port, imap_tls_mode, imap_username,
                        smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                        auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                        created_at, created_at_ms, updated_at, updated_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                              '2026-11-30T00:00:00Z', ?16, '2026-11-30T00:00:00Z', ?16)",
                    rusqlite::params![
                        r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7, r.8, r.9, r.10, r.11, r.12, r.13,
                        r.14, r.15
                    ],
                )?;
            }

            // Insert non-default before default to verify ORDER BY is_default DESC.
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Alias', 'user@icloud.com', 0, '2026-11-30T00:00:00Z', 1001)",
                rusqlite::params![i2, a1],
            )?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'M41', 'hello@customdomain.test', 1, '2026-11-30T00:00:00Z', 1002)",
                rusqlite::params![i1, a1],
            )?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Fast', 'fast@fastmail.fm', 1, '2026-11-30T00:00:00Z', 2001)",
                rusqlite::params![i3, a2],
            )?;

            conn.execute(
                "UPDATE app_settings SET global_notifications_enabled = 0, default_account_id = ?1, updated_at_ms = 5000 WHERE id = 1",
                rusqlite::params![a2],
            )?;
            Ok(())
        })
        .await
        .expect("seed snapshot rows");

    let snapshot = store
        .load_snapshot()
        .await
        .expect("load populated snapshot");
    assert!(!snapshot.settings.global_notifications_enabled);
    assert_eq!(
        snapshot.settings.default_account_id,
        Some(acct_fastmail.clone())
    );
    assert_eq!(snapshot.settings.updated_at_ms, 5000);
    assert_eq!(snapshot.accounts.len(), 4);

    let first = &snapshot.accounts[0];
    assert_eq!(first.account_id, acct_icloud);
    assert_eq!(first.provider_kind, ProviderKind::ICloud);
    assert_eq!(first.imap_port, 993);
    assert_eq!(first.imap_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(first.smtp_port, 587);
    assert_eq!(first.smtp_tls_mode, TlsMode::RequiredStartTls);
    assert!(first.auto_saves_sent);
    assert_eq!(first.envelope_from_mode, EnvelopeFromMode::SenderIdentity);
    assert_eq!(first.sync_interval, SyncInterval::Minutes1);
    assert_eq!(first.sender_identities.len(), 2);
    assert_eq!(first.sender_identities[0].identity_id, id_icloud_custom);
    assert!(first.sender_identities[0].is_default);
    assert_eq!(first.sender_identities[1].identity_id, id_icloud_primary);
    assert!(!first.sender_identities[1].is_default);

    let second = &snapshot.accounts[1];
    assert_eq!(second.provider_kind, ProviderKind::Fastmail);
    assert_eq!(second.smtp_port, 465);
    assert_eq!(second.smtp_tls_mode, TlsMode::ImplicitTls);
    assert!(!second.auto_saves_sent);
    assert_eq!(second.envelope_from_mode, EnvelopeFromMode::SmtpAuthUser);
    assert_eq!(second.sync_interval, SyncInterval::Minutes15);
    assert!(!second.notifications_enabled);
    assert_eq!(second.sender_identities.len(), 1);
    assert_eq!(second.sender_identities[0].identity_id, id_fastmail);

    assert_eq!(snapshot.accounts[2].provider_kind, ProviderKind::Gmail);
    assert_eq!(snapshot.accounts[2].sync_interval, SyncInterval::Minutes30);
    assert_eq!(snapshot.accounts[3].provider_kind, ProviderKind::Custom);
    assert_eq!(snapshot.accounts[3].imap_port, 1993);
    assert_eq!(
        snapshot.accounts[3].imap_tls_mode,
        TlsMode::RequiredStartTls
    );
    assert_eq!(snapshot.accounts[3].smtp_port, 2587);
    assert_eq!(snapshot.accounts[3].smtp_tls_mode, TlsMode::ImplicitTls);
    assert_eq!(snapshot.accounts[3].sync_interval, SyncInterval::Manual);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn open_rejects_future_schema_version_and_reopens_v1_without_overwriting_backup() {
    let (root, paths) = temp_paths("schema-ver");
    let store = SqliteStore::open(paths.clone())
        .await
        .expect("open clean v1");
    let acct_id = AccountId::new_v7().to_string();
    let acct_clone = acct_id.clone();
    store
        .write_immediate("seed_row", move |conn| {
            insert_test_account(conn, &acct_clone)
        })
        .await
        .expect("seed account");
    store.shutdown().await.expect("shutdown v1");

    std::fs::write(paths.db_backup_path(), b"sentinel-v0-backup").expect("write backup sentinel");

    let reopened = SqliteStore::open(paths.clone()).await.expect("reopen v1");
    assert_eq!(
        std::fs::read(paths.db_backup_path()).expect("read sentinel backup"),
        b"sentinel-v0-backup"
    );
    let snap = reopened
        .load_snapshot()
        .await
        .expect("load reopened snapshot");
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].account_id.as_str(), acct_id);
    reopened.shutdown().await.expect("shutdown reopened");

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open raw db");
        let future = LATEST_SCHEMA_VERSION + 1;
        conn.execute_batch(&format!("PRAGMA user_version = {future};"))
            .expect("set future version");
    }

    let err = match SqliteStore::open(paths.clone()).await {
        Ok(_) => panic!("future schema version must be rejected"),
        Err(err) => err,
    };
    assert_eq!(
        err,
        CoreError::Storage {
            op: "check_schema_version",
            kind: StorageErrorKind::SchemaVersionMismatch
        }
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn write_immediate_rolls_back_when_commit_fails_and_read_pool_drains_on_shutdown() {
    let (root, paths) = temp_paths("commit-drain");
    let store = SqliteStore::open(paths).await.expect("open store");
    let pool = store.read_pool().clone();

    // Force COMMIT failure using an invalid deferred FK constraint so subsequent writes still succeed.
    let acct_id = AccountId::new_v7().to_string();
    let bad_id = AccountId::new_v7().to_string();
    let err = store
        .write_immediate("force_commit_error", move |conn| {
            conn.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
            conn.execute(
                "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
                 VALUES (?1, ?2, 'Orphan', 'orphan@example.test', 1, '2026-11-30T00:00:00Z', 1000)",
                rusqlite::params![SenderIdentityId::new_v7().to_string(), bad_id],
            )?;
            Ok(())
        })
        .await
        .expect_err("deferred FK failure on COMMIT must fail");
    assert_eq!(
        err,
        CoreError::Storage {
            op: "force_commit_error",
            kind: StorageErrorKind::ConstraintViolation
        }
    );

    store
        .write_immediate("post_commit_error_write", move |conn| {
            insert_test_account(conn, &acct_id)
        })
        .await
        .expect("writer remains usable after COMMIT failure");

    store.shutdown().await.expect("shutdown drains read pool");
    let post_shutdown = pool
        .read("after_shutdown", |conn| {
            conn.query_row("SELECT 1", [], |r| r.get::<_, i64>(0))
        })
        .await
        .expect_err("closed read pool rejects new reads");
    assert_eq!(
        post_shutdown,
        CoreError::Runtime {
            op: "after_shutdown",
            reason: "read_pool_closed"
        }
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn shutdown_waits_for_inflight_and_cancelled_reads_before_wal_truncate() {
    let (root, paths) = temp_paths("inflight-drain");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct_id = AccountId::new_v7().to_string();
    store
        .write_immediate("seed_wal", move |conn| insert_test_account(conn, &acct_id))
        .await
        .expect("seed row");

    // 1) Active read held open across shutdown() start must delay shutdown until it finishes.
    let pool = store.read_pool().clone();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let read_task = tokio::spawn(async move {
        pool.read("held_read", move |conn| {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
            conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get::<_, i64>(0))
        })
        .await
    });
    entered_rx.await.expect("read entered blocking closure");

    // 2) Dropped/cancelled read future still running inside spawn_blocking must also block shutdown.
    let pool_cancel = store.read_pool().clone();
    let (cancel_entered_tx, cancel_entered_rx) = tokio::sync::oneshot::channel();
    let (cancel_release_tx, cancel_release_rx) = std::sync::mpsc::channel();
    let mut cancel_pinned = Box::pin(pool_cancel.read("cancelled_read", move |conn| {
        let _ = cancel_entered_tx.send(());
        let _ = cancel_release_rx.recv();
        conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get::<_, i64>(0))
    }));
    tokio::select! {
        _ = &mut cancel_pinned => panic!("cancelled_read returned before release"),
        res = cancel_entered_rx => res.expect("cancelled read entered blocking closure"),
    }
    drop(cancel_pinned);

    let mut shutdown_handle = tokio::spawn(store.shutdown());
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(60), &mut shutdown_handle)
            .await
            .is_err(),
        "shutdown must wait while active and cancelled spawn_blocking reads hold permits"
    );

    release_tx.send(()).expect("release held read");
    assert_eq!(read_task.await.expect("join read").expect("read ok"), 1);
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(60), &mut shutdown_handle)
            .await
            .is_err(),
        "shutdown must still wait for cancelled read's spawn_blocking closure"
    );

    cancel_release_tx.send(()).expect("release cancelled read");
    shutdown_handle
        .await
        .expect("join shutdown")
        .expect("shutdown succeeds without SQLITE_BUSY");

    let wal_path = paths.root().join("m41.db-wal");
    if wal_path.exists() {
        assert_eq!(std::fs::metadata(&wal_path).expect("wal meta").len(), 0);
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn pre_migration_checkpoints_wal_frames_into_backup() {
    let (root, paths) = temp_paths("pre-mig-wal");
    paths.ensure_protected_dirs().expect("dirs");

    // Hold a read-only snapshot while closing the writer so committed WAL frames remain in m41.db-wal.
    {
        let writer = SyncConnection::open(paths.db_path()).expect("open v0 writer");
        writer
            .execute_batch(
                "PRAGMA journal_mode = WAL;\n\
                 PRAGMA wal_autocheckpoint = 0;\n\
                 CREATE TABLE legacy_wal (body TEXT);\n\
                 PRAGMA user_version = 0;",
            )
            .expect("init wal v0");

        let reader = SyncConnection::open_with_flags(
            paths.db_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open snapshot reader");
        reader
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM legacy_wal;")
            .expect("pin wal snapshot");

        writer
            .execute("INSERT INTO legacy_wal (body) VALUES ('wal-frame-row')", [])
            .expect("insert into wal");
        drop(writer);
        drop(reader);
    }

    let wal_path = paths.root().join("m41.db-wal");
    assert!(
        wal_path.exists() && std::fs::metadata(&wal_path).expect("wal meta").len() > 0,
        "seed must leave uncheckpointed frames in m41.db-wal before open"
    );

    let store = SqliteStore::open(paths.clone())
        .await
        .expect("open and migrate");
    let bak_conn = SyncConnection::open_with_flags(
        paths.db_backup_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open m41.db.bak");
    let backed_up: String = bak_conn
        .query_row("SELECT body FROM legacy_wal", [], |r| r.get(0))
        .expect("wal frame must have been checkpointed into m41.db.bak");
    assert_eq!(backed_up, "wal-frame-row");
    drop(bak_conn);

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn v6_to_latest_adds_expunge_tombstones_backup_cascade_and_rollback() {
    let (root, paths) = temp_paths("v6-to-v7");
    paths.ensure_protected_dirs().expect("dirs");

    let acct = AccountId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v6 db");
        conn.execute_batch("PRAGMA foreign_keys = ON;").expect("fk");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch(MIGRATION_0002_MAILBOX_SYNC).expect("v2");
        conn.execute_batch(MIGRATION_0003_PENDING_OPS).expect("v3");
        conn.execute_batch(MIGRATION_0004_MESSAGES_FTS).expect("v4");
        conn.execute_batch(MIGRATION_0005_LOCAL_DRAFTS).expect("v5");
        conn.execute_batch(MIGRATION_0006_OUTBOX_ITEMS).expect("v6");
        conn.execute_batch("PRAGMA user_version = 6;")
            .expect("ver 6");
        insert_test_account(&conn, acct.as_str()).expect("account");
    }
    let pre_bytes = std::fs::read(paths.db_path()).expect("read v6 bytes");

    // Broken v7 SQL must roll back atomically without leaving partial objects or advancing user_version.
    {
        let mut conn = SyncConnection::open(paths.db_path()).expect("open for failed v7");
        let _ = apply_migrations(
            &mut conn,
            100,
            MIGRATION_0001_INIT,
            MIGRATION_0002_MAILBOX_SYNC,
            MIGRATION_0003_PENDING_OPS,
            MIGRATION_0004_MESSAGES_FTS,
            MIGRATION_0005_LOCAL_DRAFTS,
            MIGRATION_0006_OUTBOX_ITEMS,
            "CREATE TABLE partial_v7 (id INT); THIS IS INVALID SQL;",
            MIGRATION_0008_EXPUNGE_TOMBSTONES,
        )
        .expect_err("broken v7 SQL must fail");
        let ver: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("ver");
        assert_eq!(ver, 6);
        let partial: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'partial_v7'",
                [],
                |r| r.get(0),
            )
            .expect("check rollback");
        assert_eq!(partial, 0);
    }

    let store = SqliteStore::open(paths.clone()).await.expect("migrate v6");
    assert!(paths.db_backup_path().exists());
    assert_eq!(
        std::fs::read(paths.db_backup_path()).expect("read backup"),
        pre_bytes
    );

    let (version, columns, indexes): (u32, Vec<String>, Vec<String>) = store
        .read_pool()
        .read("check_latest_schema", |conn| {
            let ver: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
            Ok((
                ver,
                table_columns(conn, "expunge_tombstones")?,
                table_indexes(conn, "expunge_tombstones")?,
            ))
        })
        .await
        .expect("check latest schema");
    assert_eq!(version, LATEST_SCHEMA_VERSION);
    assert_eq!(
        columns,
        vec![
            "account_id",
            "standard_folder",
            "rfc_message_id_lower",
            "created_at_ms"
        ]
    );
    assert!(
        indexes
            .iter()
            .any(|name| name == "idx_expunge_tombstones_created"),
        "missing tombstone created index: {indexes:?}"
    );

    let acct_str = acct.as_str().to_owned();
    store
        .write_immediate("seed_tombstone", move |conn| {
            conn.execute(
                "INSERT INTO expunge_tombstones ( \
                    account_id, standard_folder, rfc_message_id_lower, created_at_ms \
                 ) VALUES (?1, 'sent', 'expunged@example.test', 1234)",
                rusqlite::params![acct_str],
            )
        })
        .await
        .expect("insert tombstone");

    store
        .write_immediate("delete_account", move |conn| {
            conn.execute(
                "DELETE FROM accounts WHERE account_id = ?1",
                rusqlite::params![acct.as_str()],
            )
        })
        .await
        .expect("delete account");

    let remaining: i64 = store
        .read_pool()
        .read("count_tombstones", |conn| {
            conn.query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
        })
        .await
        .expect("count tombstones");
    assert_eq!(remaining, 0, "account deletion must cascade tombstones");

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn v7_to_v8_migrates_sent_expunge_tombstones_backup_check_cascade_and_rollback() {
    let (root, paths) = temp_paths("v7-to-v8");
    paths.ensure_protected_dirs().expect("dirs");

    let acct = AccountId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v7 db");
        conn.execute_batch("PRAGMA foreign_keys = ON;").expect("fk");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch(MIGRATION_0002_MAILBOX_SYNC).expect("v2");
        conn.execute_batch(MIGRATION_0003_PENDING_OPS).expect("v3");
        conn.execute_batch(MIGRATION_0004_MESSAGES_FTS).expect("v4");
        conn.execute_batch(MIGRATION_0005_LOCAL_DRAFTS).expect("v5");
        conn.execute_batch(MIGRATION_0006_OUTBOX_ITEMS).expect("v6");
        conn.execute_batch(MIGRATION_0007_SENT_EXPUNGE_TOMBSTONES)
            .expect("v7");
        conn.execute_batch("PRAGMA user_version = 7;")
            .expect("ver 7");
        insert_test_account(&conn, acct.as_str()).expect("account");
        conn.execute(
            "INSERT INTO sent_expunge_tombstones (account_id, rfc_message_id_lower, created_at_ms) \
             VALUES (?1, 'legacy-one@example.test', 1111), (?1, 'legacy-two@example.test', 2222)",
            rusqlite::params![acct.as_str()],
        )
        .expect("seed v7 tombstones");
    }
    let pre_bytes = std::fs::read(paths.db_path()).expect("read v7 bytes");

    // Broken v8 SQL must roll back atomically without leaving partial objects or advancing user_version.
    {
        let mut conn = SyncConnection::open(paths.db_path()).expect("open for failed v8");
        let _ = apply_migrations(
            &mut conn,
            100,
            MIGRATION_0001_INIT,
            MIGRATION_0002_MAILBOX_SYNC,
            MIGRATION_0003_PENDING_OPS,
            MIGRATION_0004_MESSAGES_FTS,
            MIGRATION_0005_LOCAL_DRAFTS,
            MIGRATION_0006_OUTBOX_ITEMS,
            MIGRATION_0007_SENT_EXPUNGE_TOMBSTONES,
            "CREATE TABLE partial_v8 (id INT); DROP TABLE sent_expunge_tombstones; THIS IS INVALID SQL;",
        )
        .expect_err("broken v8 SQL must fail");
        let ver: u32 = conn
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("ver");
        assert_eq!(ver, 7);
        let partial: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'partial_v8'",
                [],
                |r| r.get(0),
            )
            .expect("check rollback");
        assert_eq!(partial, 0);
        let preserved_v7: i64 = conn
            .query_row("SELECT COUNT(*) FROM sent_expunge_tombstones", [], |r| {
                r.get(0)
            })
            .expect("v7 rows preserved");
        assert_eq!(preserved_v7, 2);
    }

    let store = SqliteStore::open(paths.clone()).await.expect("migrate v8");
    assert!(paths.db_backup_path().exists());
    assert_eq!(
        std::fs::read(paths.db_backup_path()).expect("read backup"),
        pre_bytes
    );

    let (version, old_exists, columns, indexes, migrated) = store
        .read_pool()
        .read("check_v8_schema", |conn| {
            let ver: u32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
            let old_exists: i64 = conn.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name = 'sent_expunge_tombstones'",
                [],
                |r| r.get(0),
            )?;
            let mut stmt = conn.prepare(
                "SELECT standard_folder, rfc_message_id_lower, created_at_ms \
                 FROM expunge_tombstones ORDER BY created_at_ms ASC",
            )?;
            let migrated: Vec<(String, String, i64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<rusqlite::Result<_>>()?;
            Ok((
                ver,
                old_exists,
                table_columns(conn, "expunge_tombstones")?,
                table_indexes(conn, "expunge_tombstones")?,
                migrated,
            ))
        })
        .await
        .expect("check v8 schema");
    assert_eq!(version, 8);
    assert_eq!(old_exists, 0, "sent_expunge_tombstones must be dropped");
    assert_eq!(
        columns,
        vec![
            "account_id",
            "standard_folder",
            "rfc_message_id_lower",
            "created_at_ms"
        ]
    );
    assert!(
        indexes
            .iter()
            .any(|name| name == "idx_expunge_tombstones_created"),
        "missing idx_expunge_tombstones_created: {indexes:?}"
    );
    assert_eq!(
        migrated,
        vec![
            (
                String::from("sent"),
                String::from("legacy-one@example.test"),
                1111
            ),
            (
                String::from("sent"),
                String::from("legacy-two@example.test"),
                2222
            ),
        ]
    );

    // Same (account_id, rfc_message_id_lower) can coexist across 'sent' and 'trash'.
    store
        .write_immediate("insert_trash_same_rfc", {
            let acct_str = acct.as_str().to_owned();
            move |conn| {
                conn.execute(
                    "INSERT INTO expunge_tombstones ( \
                        account_id, standard_folder, rfc_message_id_lower, created_at_ms \
                     ) VALUES (?1, 'trash', 'legacy-one@example.test', 3333)",
                    rusqlite::params![acct_str],
                )
            }
        })
        .await
        .expect("trash tombstone coexists with sent tombstone");

    // CHECK constraint rejects folders outside ('sent', 'trash').
    for bad_folder in ["inbox", "archive", "junk", "drafts"] {
        let acct_str = acct.as_str().to_owned();
        let bad = store
            .write_immediate("insert_bad_folder", move |conn| {
                conn.execute(
                    "INSERT INTO expunge_tombstones ( \
                        account_id, standard_folder, rfc_message_id_lower, created_at_ms \
                     ) VALUES (?1, ?2, 'bad@example.test', 4444)",
                    rusqlite::params![acct_str, bad_folder],
                )
            })
            .await;
        assert!(
            bad.is_err(),
            "CHECK constraint must reject standard_folder={bad_folder}"
        );
    }

    // Account deletion cascades expunge_tombstones.
    store
        .write_immediate("delete_account", move |conn| {
            conn.execute(
                "DELETE FROM accounts WHERE account_id = ?1",
                rusqlite::params![acct.as_str()],
            )
        })
        .await
        .expect("delete account");
    let remaining: i64 = store
        .read_pool()
        .read("count_v8_tombstones", |conn| {
            conn.query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
        })
        .await
        .expect("count tombstones");
    assert_eq!(remaining, 0, "account deletion must cascade tombstones");

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
