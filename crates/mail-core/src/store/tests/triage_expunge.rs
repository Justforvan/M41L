//! Integration tests for Story 2.3 `ExpungeFromTrash`, `pending_ops` durability & sync
//! overwrite protection, account-delete cascade, and `CoreHandle::triage_thread` blob cleanup.

use std::sync::Arc;

use rusqlite::{Connection as SyncConnection, params};

use super::triage::{SeedMsg, list_pending_ops, seed_thread_and_messages};
use super::{insert_test_account, temp_paths};
use crate::credentials::{InMemoryCredentialStore, SecretString};
use crate::domain::{
    AccountId, AddAccountRequest, MessageId, ProviderKind, StandardFolder, ThreadId,
    ThreadTriageAction, TlsMode, TriageOutcome,
};
use crate::error::CoreError;
use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
use crate::service::{CoreHandle, RefreshSignal};
use crate::store::SqliteStore;
use crate::sync::ingest::{BodyState, ParsedMessage};

#[tokio::test]
async fn expunge_from_trash_keeps_durable_pending_ops_protects_sync_and_cascades_on_account_delete()
{
    let (root, paths) = temp_paths("triage-expunge-durability");
    let store = SqliteStore::open(paths.clone()).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid_mixed = ThreadId::new_v7();
    let tid_trash_only = ThreadId::new_v7();
    let inbox_msg = MessageId::new_v7();
    let trash_msg_mixed = MessageId::new_v7();
    let trash_msg_solo = MessageId::new_v7();

    // Write blobs for both inbox_msg and trash_msg_mixed to test purge_message_blobs.
    let inbox_blob = paths
        .write_blob_atomic(&acct_id, &inbox_msg, "blob-keep", b"keep")
        .expect("write keep blob");
    let trash_blob = paths
        .write_blob_atomic(&acct_id, &trash_msg_mixed, "blob-del", b"delete-me")
        .expect("write del blob");

    let a = acct_id.clone();
    let tm1 = tid_mixed.clone();
    let tm2 = tid_trash_only.clone();
    let im = inbox_msg.clone();
    let tmm = trash_msg_mixed.clone();
    let tms = trash_msg_solo.clone();
    store
        .write_immediate("seed", move |conn| {
            insert_test_account(conn, a.as_str())?;
            seed_thread_and_messages(
                conn,
                &a,
                &tm1,
                &[
                    SeedMsg {
                        message_id: im,
                        folder: StandardFolder::Inbox,
                        remote_folder: "INBOX",
                        uidvalidity: 50,
                        uid: 501,
                        rfc_message_id: "<keep-501@example.test>",
                        received_at_ms: 1000,
                        is_unread: true,
                        is_starred: false,
                    },
                    SeedMsg {
                        message_id: tmm,
                        folder: StandardFolder::Trash,
                        remote_folder: "Trash",
                        uidvalidity: 60,
                        uid: 601,
                        rfc_message_id: "<del-601@example.test>",
                        received_at_ms: 2000,
                        is_unread: false,
                        is_starred: false,
                    },
                ],
            )?;
            seed_thread_and_messages(
                conn,
                &a,
                &tm2,
                &[SeedMsg {
                    message_id: tms,
                    folder: StandardFolder::Trash,
                    remote_folder: "Trash",
                    uidvalidity: 60,
                    uid: 602,
                    rfc_message_id: "<del-602@example.test>",
                    received_at_ms: 3000,
                    is_unread: false,
                    is_starred: false,
                }],
            )
        })
        .await
        .expect("seed");

    // 1. Mark inbox_msg read -> pending_ops row must protect it from sync flag overwrite!
    store
        .apply_thread_triage(
            &acct_id,
            &tid_mixed,
            StandardFolder::Inbox,
            ThreadTriageAction::SetRead(true),
        )
        .await
        .expect("set read");

    let reingest = ParsedMessage {
        message_id: MessageId::new_v7(),
        standard_folder: StandardFolder::Inbox,
        remote_folder_name: String::from("INBOX"),
        uidvalidity: 50,
        uid: 501,
        rfc_message_id: Some(String::from("<keep-501@example.test>")),
        in_reply_to: None,
        references: vec![],
        from_name: String::from("Alice"),
        from_address: String::from("alice@example.test"),
        to_addresses: vec![],
        cc_addresses: vec![],
        delivered_to: None,
        reply_to: None,
        subject: String::from("Test Subject"),
        snippet: String::from("Preview snippet"),
        received_at: String::from("2026-12-01T10:00:00Z"),
        received_at_ms: 1000,
        size_bytes: 256,
        is_unread: true,
        is_starred: true,
        has_attachments: false,
        body_state: BodyState::Cached,
        bodystructure_json: None,
        raw_html: None,
        raw_plain: None,
        attachments: vec![],
    };
    store
        .ingest_parsed_messages(&acct_id, vec![reingest])
        .await
        .expect("reingest");

    let protected_unread: i64 = store
        .read_pool()
        .read("check_protected", {
            let id = inbox_msg.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT is_unread FROM messages WHERE message_id = ?1",
                    params![id],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("check protected");
    assert_eq!(
        protected_unread, 0,
        "pending_ops must protect message flags from sync overwrite"
    );

    // 2. ExpungeFromTrash on mixed thread deletes ONLY trash_msg_mixed, preserves inbox_msg,
    //    and keeps durable pending_ops row with message_id = NULL + remote coordinates intact.
    let (exp_mixed, exp_ids) = store
        .apply_thread_triage(
            &acct_id,
            &tid_mixed,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge mixed");
    assert_eq!(
        exp_mixed,
        TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }
    );
    assert_eq!(exp_ids, vec![trash_msg_mixed.clone()]);

    for msg_id in &exp_ids {
        paths
            .purge_message_blobs(&acct_id, msg_id)
            .expect("purge expunged blobs");
    }
    assert!(
        !trash_blob.exists(),
        "expunged message blob must be deleted"
    );
    assert!(inbox_blob.exists(), "surviving message blob must remain");

    // 3. ExpungeFromTrash on trash-only thread prunes the empty thread row too.
    let (exp_solo, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid_trash_only,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge solo");
    assert_eq!(exp_solo.affected_messages, 1);

    let solo_thread_exists: i64 = store
        .read_pool()
        .read("solo_thread_gone", {
            let tid_s = tid_trash_only.as_str().to_owned();
            move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM threads WHERE thread_id = ?1",
                    params![tid_s],
                    |r| r.get(0),
                )
            }
        })
        .await
        .expect("solo thread gone");
    assert_eq!(solo_thread_exists, 0);

    let ops = list_pending_ops(&store).await;
    assert_eq!(ops.len(), 3);
    assert_eq!(ops[1].op_type, "expunge");
    assert_eq!(
        ops[1].message_id, None,
        "ON DELETE SET NULL must preserve expunge row"
    );
    assert_eq!(ops[1].source_remote_folder.as_deref(), Some("Trash"));
    assert_eq!(ops[1].expected_uidvalidity, Some(60));
    assert_eq!(ops[1].source_uid, Some(601));
    assert_eq!(
        ops[1].rfc_message_id.as_deref(),
        Some("<del-601@example.test>")
    );
    assert_eq!(ops[2].op_type, "expunge");
    assert_eq!(ops[2].source_uid, Some(602));

    let tombstone_count: i64 = store
        .read_pool()
        .read("check_no_tombstones_for_bound_expunge", |conn| {
            conn.query_row("SELECT COUNT(*) FROM expunge_tombstones", [], |r| r.get(0))
        })
        .await
        .expect("count tombstones");
    assert_eq!(
        tombstone_count, 0,
        "expunging bound Trash messages must not write expunge_tombstones"
    );

    // 4. Account deletion cascades and cleans all pending_ops rows.
    store
        .delete_account(&acct_id)
        .await
        .expect("delete account");
    let ops_after_delete = list_pending_ops(&store).await;
    assert!(
        ops_after_delete.is_empty(),
        "ON DELETE CASCADE on account_id must wipe pending_ops"
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

struct DummyOkImap;
impl ImapBackend for DummyOkImap {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
}

struct DummyOkSmtp;
impl SmtpBackend for DummyOkSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
}

#[tokio::test]
async fn core_handle_triage_thread_emits_mailbox_updated_and_purges_expunged_blobs() {
    let (root, paths) = temp_paths("core-triage-handle");
    let creds = Arc::new(InMemoryCredentialStore::new());
    let core = CoreHandle::boot_with_ports(
        paths.clone(),
        creds,
        Arc::new(DummyOkImap),
        Arc::new(DummyOkSmtp),
    )
    .await
    .expect("boot core");

    let acct = core
        .add_account(AddAccountRequest {
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Work"),
            from_email: String::from("work@example.test"),
            imap_host: String::from("imap.example.test"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("work@example.test"),
            imap_password: SecretString::new("secret"),
            smtp_host: String::from("smtp.example.test"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("work@example.test"),
            smtp_password: SecretString::new("secret"),
        })
        .await
        .expect("add account");

    let tid = ThreadId::new_v7();
    let mid = MessageId::new_v7();
    let blob_path = paths
        .write_blob_atomic(&acct.account_id, &mid, "expunge-blob", b"payload")
        .expect("write blob");

    // Seed a Trash message directly into the DB before calling CoreHandle::triage_thread.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open raw");
        seed_thread_and_messages(
            &conn,
            &acct.account_id,
            &tid,
            &[SeedMsg {
                message_id: mid.clone(),
                folder: StandardFolder::Trash,
                remote_folder: "Trash",
                uidvalidity: 99,
                uid: 991,
                rfc_message_id: "<trash-991@example.test>",
                received_at_ms: 5000,
                is_unread: false,
                is_starred: false,
            }],
        )
        .expect("seed trash msg");
    }

    let mut refresh_rx = core.subscribe_refresh();
    let outcome = core
        .triage_thread(
            &acct.account_id,
            &tid,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge via CoreHandle");

    assert_eq!(
        outcome,
        TriageOutcome {
            affected_messages: 1,
            enqueued_ops: 1,
        }
    );
    assert!(
        !blob_path.exists(),
        "CoreHandle must purge expunged blobs after commit"
    );

    let sig = refresh_rx.try_recv().expect("MailboxUpdated signal");
    assert_eq!(sig, RefreshSignal::MailboxUpdated(acct.account_id.clone()));

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn expunge_from_trash_records_folder_scoped_tombstones_only_for_uidless_sent_and_trash() {
    let (root, paths) = temp_paths("triage-expunge-tombstones");
    let store = SqliteStore::open(paths).await.expect("open store");
    let acct_id = AccountId::new_v7();
    let tid = ThreadId::new_v7();

    let a = acct_id.clone();
    let t = tid.clone();
    store
        .write_immediate("seed_tombstone_cases", move |conn| {
            insert_test_account(conn, a.as_str())?;
            for (std_folder, remote_name) in [
                ("inbox", "INBOX"),
                ("sent", "Sent"),
                ("trash", "Trash"),
                ("archive", "Archive"),
            ] {
                conn.execute(
                    "INSERT INTO folder_mappings ( \
                        account_id, standard_folder, remote_folder_name, source, updated_at_ms \
                     ) VALUES (?1, ?2, ?3, 'special_use', 1000)",
                    params![a.as_str(), std_folder, remote_name],
                )?;
            }
            conn.execute(
                "INSERT INTO threads ( \
                    thread_id, account_id, subject, snippet, latest_message_at, \
                    latest_message_at_ms, is_unread, is_starred, message_count, \
                    created_at_ms, updated_at_ms \
                 ) VALUES (?1, ?2, 'S', 'P', '2026-12-01T10:00:00Z', 1000, 0, 0, 6, 1000, 1000)",
                params![t.as_str(), a.as_str()],
            )?;
            let rows = [
                (None, None, None, Some("  Local-Sent@Example.Test  ")),
                (
                    Some("Sent"),
                    Some(300_i64),
                    None,
                    Some("Detached-Sent@Example.Test"),
                ),
                (
                    Some("Trash"),
                    None,
                    None,
                    Some("Detached-Trash@Example.Test"),
                ),
                (
                    Some("INBOX"),
                    None,
                    None,
                    Some("Detached-Inbox@Example.Test"),
                ),
                (Some("Trash"), Some(400_i64), None, Some("   ")),
                (
                    Some("Trash"),
                    Some(400_i64),
                    Some(10_i64),
                    Some("Bound-Trash@Example.Test"),
                ),
            ];
            for (idx, (remote, uv, uid, rfc)) in rows.into_iter().enumerate() {
                let mid = MessageId::new_v7();
                conn.execute(
                    "INSERT INTO messages ( \
                        message_id, account_id, thread_id, standard_folder, remote_folder_name, \
                        uidvalidity, uid, rfc_message_id, from_name, from_address, subject, \
                        snippet, received_at, received_at_ms, size_bytes, is_unread, is_starred, \
                        has_attachments, body_state, created_at_ms, updated_at_ms \
                     ) VALUES ( \
                        ?1, ?2, ?3, 'trash', ?4, ?5, ?6, ?7, 'Me', 'me@example.test', 'S', 'P', \
                        '2026-12-01T10:00:00Z', ?8, 32, 0, 0, 0, 'Cached', 1000, 1000 \
                     )",
                    params![
                        mid.as_str(),
                        a.as_str(),
                        t.as_str(),
                        remote,
                        uv,
                        uid,
                        rfc,
                        1000 + idx as i64,
                    ],
                )?;
            }
            Ok(())
        })
        .await
        .expect("seed");

    let (outcome, _) = store
        .apply_thread_triage(
            &acct_id,
            &tid,
            StandardFolder::Trash,
            ThreadTriageAction::ExpungeFromTrash,
        )
        .await
        .expect("expunge all");
    assert_eq!(outcome.affected_messages, 6);
    assert_eq!(outcome.enqueued_ops, 6);

    let tombstones: Vec<(String, String)> = store
        .read_pool()
        .read("read_tombstones", |conn| {
            let mut stmt = conn.prepare(
                "SELECT standard_folder, rfc_message_id_lower FROM expunge_tombstones \
                 ORDER BY standard_folder ASC, rfc_message_id_lower ASC",
            )?;
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })
        .await
        .expect("read tombstones");
    assert_eq!(
        tombstones,
        vec![
            (
                String::from("sent"),
                String::from("detached-sent@example.test")
            ),
            (
                String::from("sent"),
                String::from("local-sent@example.test")
            ),
            (
                String::from("trash"),
                String::from("detached-trash@example.test")
            ),
        ]
    );

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
