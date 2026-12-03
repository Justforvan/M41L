//! Unit and integration tests for Story 2.1: 90-day windowed IMAP sync, folder mapping,
//! Copy-Commit-Sweep inline blobs, JWZ-lite threading, socket budgets, and MissingCredentials pause.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use jiff::Timestamp;
use rusqlite::Connection as SyncConnection;
use tokio::sync::Notify;

use super::folders::{RemoteMailbox, SpecialUse, resolve_folder_mappings};
use super::ingest::{
    BlobState, BodyState, MAX_ATTACHMENTS_PER_MESSAGE, RawImapMessage, SYNC_WINDOW_MS,
    parse_imap_message,
};
use super::threading::{normalize_message_id, parse_reference_ids, resolve_thread_candidates};
use super::worker::SyncTimingConfig;
use crate::credentials::{CredentialSlot, CredentialStore, InMemoryCredentialStore, SecretString};
use crate::domain::{
    AccountId, AccountPreferenceUpdate, AddAccountRequest, FolderMappingSource, MessageId,
    ProviderKind, StandardFolder, SyncConnectivity, SyncInterval, ThreadId, TlsMode,
};
use crate::error::CoreError;
use crate::net::{
    BoxFuture, ConnectionParams, FetchedFullMessage, FetchedHeader, IdleOutcome, ImapBackend,
    ImapSyncSession, SelectedMailbox, SmtpBackend,
};
use crate::service::{CoreEvent, CoreHandle, NoopAccountRemovalHook, RefreshSignal};
use crate::storage_paths::AppPaths;
use crate::store::{LATEST_SCHEMA_VERSION, MIGRATION_0001_INIT};

fn temp_paths(tag: &str) -> (PathBuf, AppPaths) {
    let root = std::env::temp_dir().join(format!(
        "m41l-sync-test-{tag}-{}",
        uuid::Uuid::new_v4()
    ));
    (root.clone(), AppPaths::from_root(root))
}

#[derive(Debug, Clone)]
struct MockMessage {
    uid: u32,
    internal_date_ms: i64,
    size_bytes: u64,
    is_unread: bool,
    is_starred: bool,
    bodystructure: String,
    header_bytes: Vec<u8>,
    rfc822_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct MockFolder {
    uidvalidity: u32,
    special_use: Option<SpecialUse>,
    messages: Vec<MockMessage>,
}

#[derive(Default)]
struct MockImapState {
    folders: HashMap<String, MockFolder>,
    supports_idle: bool,
    session_opens: usize,
    fail_next_opens: usize,
    fetch_rfc822_uids: Vec<u32>,
    fetch_header_uids: Vec<u32>,
}

struct MockImapBackend {
    state: Arc<StdMutex<MockImapState>>,
}

impl MockImapBackend {
    fn new(state: MockImapState) -> Self {
        Self {
            state: Arc::new(StdMutex::new(state)),
        }
    }
}

impl ImapBackend for MockImapBackend {
    fn supports_sync(&self) -> bool {
        true
    }

    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }

    fn open_sync_session<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<Box<dyn ImapSyncSession>, CoreError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let supports_idle = {
                let mut g = state.lock().unwrap();
                g.session_opens += 1;
                if g.fail_next_opens > 0 {
                    g.fail_next_opens -= 1;
                    return Err(CoreError::ConnectionFailed {
                        host: String::from("imap.example.com"),
                        port: 993,
                        reason: "mock_transient_open_failure",
                    });
                }
                g.supports_idle
            };
            Ok(Box::new(MockImapSession {
                state,
                selected: None,
                supports_idle,
            }) as Box<dyn ImapSyncSession>)
        })
    }
}

struct MockImapSession {
    state: Arc<StdMutex<MockImapState>>,
    selected: Option<String>,
    supports_idle: bool,
}

impl ImapSyncSession for MockImapSession {
    fn supports_idle(&self) -> bool {
        self.supports_idle
    }

    fn list_mailboxes(&mut self) -> BoxFuture<'_, Result<Vec<RemoteMailbox>, CoreError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            let g = state.lock().unwrap();
            let mut out: Vec<RemoteMailbox> = g
                .folders
                .iter()
                .map(|(name, f)| RemoteMailbox {
                    name: name.clone(),
                    special_use: f.special_use,
                    selectable: true,
                })
                .collect();
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(out)
        })
    }

    fn select_mailbox<'a>(
        &'a mut self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<SelectedMailbox, CoreError>> {
        let state = Arc::clone(&self.state);
        let name_owned = name.to_owned();
        Box::pin(async move {
            let g = state.lock().unwrap();
            let found = g
                .folders
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case(&name_owned));
            let Some((actual_name, folder)) = found else {
                return Err(CoreError::ConnectionFailed {
                    host: String::from("mock.imap"),
                    port: 993,
                    reason: "folder_not_found",
                });
            };
            let uv = folder.uidvalidity;
            let exists = folder.messages.len() as u32;
            let actual = actual_name.clone();
            drop(g);
            self.selected = Some(actual);
            Ok(SelectedMailbox {
                uidvalidity: uv,
                exists,
            })
        })
    }

    fn uid_search_since<'a>(
        &'a mut self,
        _since_date_imap: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u32>, CoreError>> {
        let state = Arc::clone(&self.state);
        let selected = self.selected.clone();
        Box::pin(async move {
            let cutoff = Timestamp::now().as_millisecond().saturating_sub(SYNC_WINDOW_MS);
            let g = state.lock().unwrap();
            let Some(name) = selected else {
                return Ok(Vec::new());
            };
            let Some(folder) = g.folders.get(&name) else {
                return Ok(Vec::new());
            };
            let mut uids: Vec<u32> = folder
                .messages
                .iter()
                .filter(|m| m.internal_date_ms >= cutoff)
                .map(|m| m.uid)
                .collect();
            uids.sort_unstable();
            Ok(uids)
        })
    }

    fn uid_search_all(&mut self) -> BoxFuture<'_, Result<Vec<u32>, CoreError>> {
        let state = Arc::clone(&self.state);
        let selected = self.selected.clone();
        Box::pin(async move {
            let g = state.lock().unwrap();
            let Some(name) = selected else {
                return Ok(Vec::new());
            };
            let Some(folder) = g.folders.get(&name) else {
                return Ok(Vec::new());
            };
            let mut uids: Vec<u32> = folder.messages.iter().map(|m| m.uid).collect();
            uids.sort_unstable();
            Ok(uids)
        })
    }

    fn uid_fetch_headers<'a>(
        &'a mut self,
        uids: &'a [u32],
    ) -> BoxFuture<'a, Result<Vec<FetchedHeader>, CoreError>> {
        let state = Arc::clone(&self.state);
        let selected = self.selected.clone();
        let wanted: HashSet<u32> = uids.iter().copied().collect();
        Box::pin(async move {
            let mut g = state.lock().unwrap();
            g.fetch_header_uids.extend(uids.iter().copied());
            let Some(name) = selected else {
                return Ok(Vec::new());
            };
            let Some(folder) = g.folders.get(&name) else {
                return Ok(Vec::new());
            };
            Ok(folder
                .messages
                .iter()
                .filter(|m| wanted.contains(&m.uid))
                .map(|m| FetchedHeader {
                    uid: m.uid,
                    internal_date_ms: Some(m.internal_date_ms),
                    size_bytes: m.size_bytes,
                    is_unread: m.is_unread,
                    is_starred: m.is_starred,
                    bodystructure_json: Some(m.bodystructure.clone()),
                    header_bytes: m.header_bytes.clone(),
                })
                .collect())
        })
    }

    fn uid_fetch_rfc822<'a>(
        &'a mut self,
        uids: &'a [u32],
    ) -> BoxFuture<'a, Result<Vec<FetchedFullMessage>, CoreError>> {
        let state = Arc::clone(&self.state);
        let selected = self.selected.clone();
        let wanted: HashSet<u32> = uids.iter().copied().collect();
        Box::pin(async move {
            let mut g = state.lock().unwrap();
            g.fetch_rfc822_uids.extend(uids.iter().copied());
            let Some(name) = selected else {
                return Ok(Vec::new());
            };
            let Some(folder) = g.folders.get(&name) else {
                return Ok(Vec::new());
            };
            Ok(folder
                .messages
                .iter()
                .filter(|m| wanted.contains(&m.uid))
                .map(|m| FetchedFullMessage {
                    uid: m.uid,
                    internal_date_ms: Some(m.internal_date_ms),
                    size_bytes: m.size_bytes,
                    is_unread: m.is_unread,
                    is_starred: m.is_starred,
                    bodystructure_json: Some(m.bodystructure.clone()),
                    rfc822_bytes: m.rfc822_bytes.clone(),
                })
                .collect())
        })
    }

    fn idle_until(
        &mut self,
        max_duration: Duration,
        interrupt: Arc<Notify>,
    ) -> BoxFuture<'_, Result<IdleOutcome, CoreError>> {
        Box::pin(async move {
            tokio::select! {
                _ = tokio::time::sleep(max_duration) => Ok(IdleOutcome::CycleElapsed),
                _ = interrupt.notified() => Ok(IdleOutcome::Interrupted),
            }
        })
    }

    fn logout(self: Box<Self>) -> BoxFuture<'static, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
}

struct OkSmtpBackend;
impl SmtpBackend for OkSmtpBackend {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async { Ok(()) })
    }
}

struct CountingMissingCredStore {
    get_calls: AtomicUsize,
}

impl CredentialStore for CountingMissingCredStore {
    fn set(
        &self,
        _account_id: &AccountId,
        _slot: CredentialSlot,
        _secret: &SecretString,
    ) -> Result<(), CoreError> {
        Ok(())
    }

    fn get(&self, account_id: &AccountId, _slot: CredentialSlot) -> Result<SecretString, CoreError> {
        self.get_calls.fetch_add(1, Ordering::SeqCst);
        Err(CoreError::MissingCredentials {
            account_id: account_id.clone(),
        })
    }

    fn delete(&self, _account_id: &AccountId, _slot: CredentialSlot) -> Result<(), CoreError> {
        Ok(())
    }
}

fn sample_add_request() -> AddAccountRequest {
    AddAccountRequest {
        provider_kind: ProviderKind::Custom,
        display_name: String::from("Work"),
        from_email: String::from("alice@example.com"),
        imap_host: String::from("imap.example.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("alice@example.com"),
        imap_password: SecretString::new("secret-imap"),
        smtp_host: String::from("smtp.example.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("alice@example.com"),
        smtp_password: SecretString::new("secret-smtp"),
    }
}

#[test]
fn folder_mapping_precedence_and_canonical_inbox_and_no_drafts() {
    let acct_id = AccountId::new_v7();
    let discovered = vec![
        RemoteMailbox {
            name: String::from("inbox"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Sent Items"),
            special_use: Some(SpecialUse::Sent),
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Sent"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("CustomSent"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Archive"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Deleted"),
            special_use: Some(SpecialUse::Trash),
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Junk"),
            special_use: None,
            selectable: true,
        },
        RemoteMailbox {
            name: String::from("Drafts"),
            special_use: None,
            selectable: true,
        },
    ];

    let mut manual = HashMap::new();
    manual.insert(StandardFolder::Sent, String::from("CustomSent"));

    let resolved = resolve_folder_mappings(&acct_id, ProviderKind::Custom, &discovered, &manual);
    assert_eq!(resolved.len(), 5);
    assert!(resolved.iter().all(|m| m.standard_folder != StandardFolder::Drafts));

    let by_sf: HashMap<_, _> = resolved
        .iter()
        .map(|m| (m.standard_folder, (m.remote_folder_name.as_str(), m.source)))
        .collect();
    assert_eq!(
        by_sf[&StandardFolder::Inbox],
        ("INBOX", FolderMappingSource::PresetFallback)
    );
    assert_eq!(
        by_sf[&StandardFolder::Sent],
        ("CustomSent", FolderMappingSource::ManualOverride)
    );
    assert_eq!(
        by_sf[&StandardFolder::Trash],
        ("Deleted", FolderMappingSource::SpecialUse)
    );
    assert_eq!(
        by_sf[&StandardFolder::Archive],
        ("Archive", FolderMappingSource::PresetFallback)
    );
    assert_eq!(
        by_sf[&StandardFolder::Junk],
        ("Junk", FolderMappingSource::PresetFallback)
    );
}

#[test]
fn jwz_lite_normalization_cycle_breaking_and_earliest_uuidv7_merge() {
    assert_eq!(
        normalize_message_id("  <abc@example.com>  ").as_deref(),
        Some("abc@example.com")
    );
    assert_eq!(normalize_message_id("<>"), None);

    // Self-reference and duplicates must be stripped without infinite loops.
    let refs = parse_reference_ids(
        &["<self@x> <a@x> <b@x> <a@x> <self@x>"],
        Some("<self@x>"),
    );
    assert_eq!(refs, vec!["a@x", "b@x"]);

    let t1 = ThreadId::parse("01900000-0000-7000-8000-000000000001").unwrap();
    let t2 = ThreadId::parse("01900000-0000-7000-8000-000000000002").unwrap();
    let t3 = ThreadId::parse("01900000-0000-7000-8000-000000000003").unwrap();
    let res = resolve_thread_candidates(&[t3.clone(), t1.clone(), t2.clone(), t1.clone()]);
    assert_eq!(res.surviving_thread_id, t1);
    assert_eq!(res.merged_thread_ids, vec![t2, t3]);
    assert!(!res.created_new_thread);
}

#[test]
fn ingestion_enforces_90d_25mb_nesting_and_200_attachment_caps() {
    let now_ms = Timestamp::now().as_millisecond();
    let ten_days_ago = now_ms - 10 * 24 * 60 * 60 * 1000;
    let old_120d = now_ms - 120 * 24 * 60 * 60 * 1000;

    // 1. Recent message with inline cid:logo + non-inline PDF attachment.
    let multipart = concat!(
        "From: Alice <alice@example.com>\r\n",
        "To: bob@example.com\r\n",
        "Message-ID: <m1@example.com>\r\n",
        "Delivered-To: bob+tag@example.com\r\n",
        "Reply-To: reply@example.com\r\n",
        "Subject: Welcome\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"mix\"\r\n\r\n",
        "--mix\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Hello,\r\n   world!\u{202E}\r\n",
        "--mix\r\n",
        "Content-Type: image/png; name=\"logo.png\"\r\n",
        "Content-ID: <logo@cid>\r\n",
        "Content-Disposition: inline; filename=\"logo.png\"\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "iVBORw0KGgo=\r\n",
        "--mix\r\n",
        "Content-Type: application/pdf; name=\"doc.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"doc.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "JVBERi0xLjQ=\r\n",
        "--mix--\r\n"
    );
    let parsed_recent = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("inbox"),
            uidvalidity: 1,
            uid: 10,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: multipart.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"MIXED\")")),
            raw_bytes: multipart.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_recent.remote_folder_name, "INBOX");
    assert_eq!(parsed_recent.body_state, BodyState::Cached);
    assert_eq!(parsed_recent.snippet, "Hello, world!");
    assert_eq!(parsed_recent.delivered_to.as_deref(), Some("bob+tag@example.com"));
    assert_eq!(parsed_recent.reply_to.as_deref(), Some("reply@example.com"));
    assert!(parsed_recent.has_attachments);
    assert_eq!(parsed_recent.attachments.len(), 2);

    let inline_att = parsed_recent
        .attachments
        .iter()
        .find(|a| a.is_inline)
        .expect("inline cid part");
    assert_eq!(inline_att.content_id.as_deref(), Some("logo@cid"));
    assert_eq!(inline_att.blob_state, BlobState::Cached);
    assert!(inline_att.blob_uuid.is_some());
    assert!(inline_att.inline_bytes.is_some());

    let remote_att = parsed_recent
        .attachments
        .iter()
        .find(|a| !a.is_inline)
        .expect("non-inline attachment");
    assert_eq!(remote_att.filename, "doc.pdf");
    assert_eq!(remote_att.blob_state, BlobState::RemoteOnly);
    assert!(remote_att.blob_uuid.is_none());

    // 2. >90d message -> HeadersOnly.
    let parsed_old = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 11,
            internal_date_ms: Some(old_120d),
            size_bytes: 2048,
            is_unread: false,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"TEXT\" \"PLAIN\")")),
            raw_bytes: multipart.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_old.body_state, BodyState::HeadersOnly);
    assert!(parsed_old.raw_plain.is_none());
    assert!(parsed_old.attachments.is_empty());

    // 3. 30 MB message -> HeadersOnly.
    let parsed_oversized = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 12,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: 30 * 1024 * 1024,
            is_unread: true,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"MIXED\")")),
            raw_bytes: multipart.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_oversized.body_state, BodyState::HeadersOnly);

    // 4. >200 attachments capped safely at 200 without panic.
    let mut huge_mime = String::from(
        "From: a@example.com\r\nSubject: Many\r\nMIME-Version: 1.0\r\nContent-Type: multipart/mixed; boundary=\"b\"\r\n\r\n",
    );
    for i in 0..215 {
        huge_mime.push_str(&format!(
            "--b\r\nContent-Type: application/octet-stream; name=\"f{i}.bin\"\r\nContent-Disposition: attachment; filename=\"f{i}.bin\"\r\n\r\nAA==\r\n"
        ));
    }
    huge_mime.push_str("--b--\r\n");
    let parsed_many = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 13,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: huge_mime.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: huge_mime.into_bytes(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed_many.attachments.len(), MAX_ATTACHMENTS_PER_MESSAGE);
}

#[tokio::test]
async fn v1_to_v2_migration_and_startup_orphan_blob_gc_run_cleanly() {
    let (root, paths) = temp_paths("v1-to-v2-gc");
    paths.ensure_protected_dirs().expect("dirs");

    // Seed a real v1 database with one account.
    let acct_id = AccountId::new_v7();
    let ident_id = crate::domain::SenderIdentityId::new_v7();
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open v1 db");
        conn.execute_batch(MIGRATION_0001_INIT).expect("apply v1");
        conn.execute_batch("PRAGMA user_version = 1;").expect("v1");
        conn.execute(
            "INSERT INTO accounts (
                account_id, display_name, provider_kind,
                imap_host, imap_port, imap_tls_mode, imap_username,
                smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                created_at, created_at_ms, updated_at, updated_at_ms
            ) VALUES (?1, 'Legacy', 'custom', 'imap.example.com', 993, 'implicit_tls', 'u',
                      'smtp.example.com', 587, 'required_starttls', 'u', 0, 'sender_identity',
                      'manual', 1, '2026-01-01T00:00:00Z', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![acct_id.as_str()],
        )
        .expect("insert v1 account");
        conn.execute(
            "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
             VALUES (?1, ?2, 'Legacy', 'legacy@example.com', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![ident_id.as_str(), acct_id.as_str()],
        )
        .expect("insert v1 identity");
    }

    // Plant an orphan blob + leftover .part file before boot.
    let orphan_msg = MessageId::new_v7();
    let orphan_blob = paths
        .write_blob_atomic(&acct_id, &orphan_msg, "orphan-uuid-1", b"stale-bytes")
        .expect("write orphan blob");
    let orphan_part = orphan_blob.with_extension("part");
    std::fs::write(&orphan_part, b"partial").expect("write part");
    assert!(orphan_blob.exists());
    assert!(orphan_part.exists());

    let creds = Arc::new(InMemoryCredentialStore::default());
    creds
        .set(&acct_id, CredentialSlot::ImapPass, &SecretString::new("pw"))
        .unwrap();
    let imap = Arc::new(MockImapBackend::new(MockImapState::default()));
    let smtp = Arc::new(OkSmtpBackend);

    let core = CoreHandle::boot_with_ports(paths.clone(), creds, imap, smtp)
        .await
        .expect("boot upgrades v1 -> v2");

    // Pre-migration backup exists, orphan blobs were swept, account preserved.
    assert!(paths.db_backup_path().exists());
    assert!(!orphan_blob.exists(), "orphan .bin must be swept on startup");
    assert!(!orphan_part.exists(), "orphan .part must be swept on startup");

    let snap = core.snapshot().await.expect("snapshot");
    assert_eq!(snap.accounts.len(), 1);
    assert_eq!(snap.accounts[0].account_id, acct_id);

    // Check schema version is 2 and worker priority slot enforces 1 permit.
    let version: u32 = {
        let conn = SyncConnection::open(paths.db_path()).expect("open upgraded db");
        conn.query_row("PRAGMA user_version;", [], |r| r.get(0))
            .expect("user_version")
    };
    assert_eq!(version, LATEST_SCHEMA_VERSION);

    let permit = core
        .sync_supervisor()
        .acquire_priority_slot(&acct_id)
        .await
        .expect("acquire 1 priority permit");
    let (_, avail_prio) = core
        .sync_supervisor()
        .socket_permits_snapshot(&acct_id)
        .await
        .expect("worker running");
    assert_eq!(avail_prio, 0);
    drop(permit);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn end_to_end_sync_ingests_windowed_messages_inline_blobs_and_merges_late_parent() {
    let (root, paths) = temp_paths("e2e-sync");
    let now_ms = Timestamp::now().as_millisecond();
    let ten_days_ago = now_ms - 10 * 24 * 60 * 60 * 1000;
    let old_120d = now_ms - 120 * 24 * 60 * 60 * 1000;

    let child_a_raw = concat!(
        "From: Bob <bob@example.com>\r\n",
        "Message-ID: <child-a@example.com>\r\n",
        "In-Reply-To: <parent@example.com>\r\n",
        "References: <parent@example.com>\r\n",
        "Subject: Re: Project\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/related; boundary=\"rel\"\r\n\r\n",
        "--rel\r\n",
        "Content-Type: text/plain; charset=utf-8\r\n\r\n",
        "Child A body\r\n",
        "--rel\r\n",
        "Content-Type: image/png; name=\"sig.png\"\r\n",
        "Content-ID: <sig@cid>\r\n",
        "Content-Disposition: inline\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "iVBORw0KGgo=\r\n",
        "--rel--\r\n"
    );
    let child_b_raw = concat!(
        "From: Carol <carol@example.com>\r\n",
        "Message-ID: <child-b@example.com>\r\n",
        "In-Reply-To: <parent@example.com>\r\n",
        "References: <parent@example.com>\r\n",
        "Subject: Re: Project\r\n\r\n",
        "Child B body\r\n"
    );
    let parent_raw = concat!(
        "From: Alice <alice@example.com>\r\n",
        "Message-ID: <parent@example.com>\r\n",
        "Subject: Project\r\n\r\n",
        "Root parent body\r\n"
    );
    let old_hdr = concat!(
        "From: Old <old@example.com>\r\n",
        "Message-ID: <old@example.com>\r\n",
        "Subject: Archive Note\r\n\r\n"
    );
    let huge_hdr = concat!(
        "From: Huge <huge@example.com>\r\n",
        "Message-ID: <huge@example.com>\r\n",
        "Subject: 30MB Video\r\n\r\n"
    );

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 100,
            special_use: None,
            messages: vec![
                MockMessage {
                    uid: 1,
                    internal_date_ms: ten_days_ago,
                    size_bytes: child_a_raw.len() as u64,
                    is_unread: true,
                    is_starred: false,
                    bodystructure: String::from("(\"RELATED\")"),
                    header_bytes: child_a_raw.as_bytes().to_vec(),
                    rfc822_bytes: child_a_raw.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 2,
                    internal_date_ms: ten_days_ago + 1000,
                    size_bytes: child_b_raw.len() as u64,
                    is_unread: true,
                    is_starred: true,
                    bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                    header_bytes: child_b_raw.as_bytes().to_vec(),
                    rfc822_bytes: child_b_raw.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 3,
                    internal_date_ms: ten_days_ago + 2000,
                    size_bytes: parent_raw.len() as u64,
                    is_unread: false,
                    is_starred: false,
                    bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                    header_bytes: parent_raw.as_bytes().to_vec(),
                    rfc822_bytes: parent_raw.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 4,
                    internal_date_ms: old_120d,
                    size_bytes: 512,
                    is_unread: false,
                    is_starred: false,
                    bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                    header_bytes: old_hdr.as_bytes().to_vec(),
                    rfc822_bytes: old_hdr.as_bytes().to_vec(),
                },
                MockMessage {
                    uid: 5,
                    internal_date_ms: ten_days_ago + 3000,
                    size_bytes: 30 * 1024 * 1024,
                    is_unread: true,
                    is_starred: false,
                    bodystructure: String::from("(\"VIDEO\" \"MP4\")"),
                    header_bytes: huge_hdr.as_bytes().to_vec(),
                    rfc822_bytes: Vec::new(),
                },
            ],
        },
    );
    folders.insert(
        String::from("ArchiveOld"),
        MockFolder {
            uidvalidity: 200,
            special_use: Some(SpecialUse::Archive),
            messages: vec![MockMessage {
                uid: 1,
                internal_date_ms: ten_days_ago,
                size_bytes: parent_raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"From: x@example.com\r\nMessage-ID: <arch1@example.com>\r\nSubject: OldArch\r\n\r\n".to_vec(),
                rfc822_bytes: b"From: x@example.com\r\nMessage-ID: <arch1@example.com>\r\nSubject: OldArch\r\n\r\nOldArch body\r\n".to_vec(),
            }],
        },
    );
    folders.insert(
        String::from("ArchiveNew"),
        MockFolder {
            uidvalidity: 201,
            special_use: None,
            messages: vec![MockMessage {
                uid: 1,
                internal_date_ms: ten_days_ago,
                size_bytes: parent_raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"From: y@example.com\r\nMessage-ID: <arch2@example.com>\r\nSubject: NewArch\r\n\r\n".to_vec(),
                rfc822_bytes: b"From: y@example.com\r\nMessage-ID: <arch2@example.com>\r\nSubject: NewArch\r\n\r\nNewArch body\r\n".to_vec(),
            }],
        },
    );
    folders.insert(
        String::from("Sent"),
        MockFolder {
            uidvalidity: 300,
            special_use: Some(SpecialUse::Sent),
            messages: Vec::new(),
        },
    );
    folders.insert(
        String::from("Drafts"),
        MockFolder {
            uidvalidity: 400,
            special_use: None,
            messages: vec![MockMessage {
                uid: 99,
                internal_date_ms: ten_days_ago,
                size_bytes: 64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes: b"Subject: NeverSyncDraft\r\n\r\n".to_vec(),
                rfc822_bytes: b"Subject: NeverSyncDraft\r\n\r\nDraft\r\n".to_vec(),
            }],
        },
    );

    let imap = Arc::new(MockImapBackend::new(MockImapState {
        folders,
        supports_idle: false,
        ..Default::default()
    }));
    let creds = Arc::new(InMemoryCredentialStore::default());
    let smtp = Arc::new(OkSmtpBackend);
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(20),
        max_backoff: Duration::from_millis(80),
        max_idle_cycle: Duration::from_millis(100),
        poll_override: Some(Duration::from_secs(60)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        creds,
        Arc::clone(&imap) as Arc<dyn ImapBackend>,
        smtp,
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot core");

    let mut ctrl_rx = core.take_control_receiver().await.expect("control rx");
    let acct = core
        .add_account(sample_add_request())
        .await
        .expect("add account");

    // Wait for lossless InitialSyncCompleted and ThreadMerged events.
    let mut saw_initial = false;
    let mut saw_merge = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while (!saw_initial || !saw_merge) && tokio::time::Instant::now() < deadline {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(500), ctrl_rx.recv()).await
        {
            match ev {
                CoreEvent::InitialSyncCompleted(id) if id == acct.account_id => saw_initial = true,
                CoreEvent::ThreadMerged {
                    account_id,
                    merged_thread_ids,
                    ..
                } if account_id == acct.account_id => {
                    assert_eq!(merged_thread_ids.len(), 1);
                    saw_merge = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_initial, "must emit lossless InitialSyncCompleted");
    assert!(saw_merge, "must emit lossless ThreadMerged for late parent");

    // Inspect SQLite: verify Drafts never synced, 30MB & >90d are HeadersOnly, inline blob exists on disk,
    // and Child A + Child B + Parent P share one thread_id.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let drafts_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'Drafts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(drafts_count, 0, "remote Drafts must never be synced");

        let merged_threads: Vec<String> = conn
            .prepare(
                "SELECT DISTINCT thread_id FROM messages \
                 WHERE rfc_message_id IN ('child-a@example.com', 'child-b@example.com', 'parent@example.com')",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(merged_threads.len(), 1, "all 3 messages must share surviving thread_id");

        let old_state: String = conn
            .query_row(
                "SELECT body_state FROM messages WHERE rfc_message_id = 'old@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_state, "HeadersOnly");

        let huge_state: String = conn
            .query_row(
                "SELECT body_state FROM messages WHERE rfc_message_id = 'huge@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(huge_state, "HeadersOnly");

        // Worker must never invoke uid_fetch_rfc822 for >90d (UID 4) or >25 MB (UID 5) messages.
        let rfc822_uids = imap.state.lock().unwrap().fetch_rfc822_uids.clone();
        assert!(
            rfc822_uids.contains(&1) && rfc822_uids.contains(&2) && rfc822_uids.contains(&3),
            "expected recent <=25 MB UIDs 1, 2, 3 in fetch_rfc822_uids, got {rfc822_uids:?}"
        );
        assert!(
            !rfc822_uids.contains(&4) && !rfc822_uids.contains(&5),
            "UID 4 (>90d) and UID 5 (30 MB) must never be passed to uid_fetch_rfc822: {rfc822_uids:?}"
        );

        let (msg_id, blob_uuid): (String, String) = conn
            .query_row(
                "SELECT message_id, blob_uuid FROM attachments WHERE content_id = 'sig@cid' AND blob_state = 'Cached'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let blob_file = paths.blob_path(
            &acct.account_id,
            &MessageId::parse(&msg_id).unwrap(),
            &blob_uuid,
        );
        assert!(blob_file.exists(), "inline cid blob must exist on disk");
    }

    // Verify collision rejection and Inbox non-remappability.
    let inbox_err = core
        .update_account_preferences(
            &acct.account_id,
            AccountPreferenceUpdate::SetFolderMapping {
                standard_folder: StandardFolder::Inbox,
                remote_folder_name: Some(String::from("ArchiveNew")),
            },
        )
        .await
        .expect_err("Inbox cannot be remapped");
    assert_eq!(
        inbox_err,
        CoreError::Validation("Inbox mapping cannot be changed")
    );

    let collision_err = core
        .update_account_preferences(
            &acct.account_id,
            AccountPreferenceUpdate::SetFolderMapping {
                standard_folder: StandardFolder::Archive,
                remote_folder_name: Some(String::from("Sent")),
            },
        )
        .await
        .expect_err("colliding override must be rejected");
    assert_eq!(collision_err, CoreError::Validation("Folder already mapped"));

    // Valid Archive remap clears ArchiveOld rows and hot-reloads worker to sync ArchiveNew.
    core.update_account_preferences(
        &acct.account_id,
        AccountPreferenceUpdate::SetFolderMapping {
            standard_folder: StandardFolder::Archive,
            remote_folder_name: Some(String::from("ArchiveNew")),
        },
    )
    .await
    .expect("remap Archive -> ArchiveNew");

    // Wait briefly for hot-reloaded worker to ingest ArchiveNew.
    let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let new_arch: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'ArchiveNew'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let old_arch: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'ArchiveOld'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        if new_arch == 1 && old_arch == 0 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < wait_deadline,
            "remap did not clear ArchiveOld ({old_arch}) and sync ArchiveNew ({new_arch})"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Trigger repeated ManualSyncs and verify zero duplicate message rows.
    core.manual_sync(Some(acct.account_id.clone()))
        .await
        .expect("manual sync 1");
    core.manual_sync(Some(acct.account_id.clone()))
        .await
        .expect("manual sync 2");
    tokio::time::sleep(Duration::from_millis(120)).await;
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let inbox_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE remote_folder_name = 'INBOX'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(inbox_count, 5, "ManualSync must not duplicate messages");
    }

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn missing_credentials_pauses_worker_cleanly_without_spin_loop() {
    let (root, paths) = temp_paths("missing-creds");
    let creds = Arc::new(CountingMissingCredStore {
        get_calls: AtomicUsize::new(0),
    });
    let imap = Arc::new(MockImapBackend::new(MockImapState::default()));
    let smtp = Arc::new(OkSmtpBackend);
    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(10),
        max_backoff: Duration::from_millis(20),
        max_idle_cycle: Duration::from_millis(50),
        poll_override: Some(Duration::from_millis(20)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        Arc::clone(&creds) as Arc<dyn CredentialStore>,
        imap,
        smtp,
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot");

    let mut refresh_rx = core.subscribe_refresh();
    let acct = core
        .add_account(sample_add_request())
        .await
        .expect("add account");

    let mut saw_missing = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while !saw_missing && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(status))) =
            tokio::time::timeout(Duration::from_millis(300), refresh_rx.recv()).await
            && status.account_id == acct.account_id
            && status.missing_credentials
        {
            assert_eq!(status.connectivity, SyncConnectivity::Offline);
            saw_missing = true;
        }
    }
    assert!(saw_missing, "must emit SyncStatusChanged with missing_credentials=true");

    // Wait 120ms (> 6x max_backoff) and verify zero spin-loop retries occurred.
    let calls_at_pause = creds.get_calls.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        creds.get_calls.load(Ordering::SeqCst),
        calls_at_pause,
        "worker must not spin-loop while paused on MissingCredentials"
    );

    // Switching to Manual interval persists cleanly offline.
    let updated = core
        .update_account_preferences(
            &acct.account_id,
            AccountPreferenceUpdate::SetSyncInterval {
                sync_interval: SyncInterval::Manual,
            },
        )
        .await
        .expect("set manual interval");
    assert_eq!(updated.sync_interval, SyncInterval::Manual);

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn special_use_two_pass_and_html_snippet_and_rfc3501_sections_work() {
    // 1. SpecialUse for a later folder (Trash) must not be stolen by earlier folder's PresetFallback (Archive).
    let acct_id = AccountId::new_v7();
    let discovered = vec![
        RemoteMailbox {
            name: String::from("INBOX"),
            special_use: None,
            selectable: true,
        },
        // Named "Archive" (matches Custom PresetFallback for Archive) yet carries \Trash SpecialUse!
        RemoteMailbox {
            name: String::from("Archive"),
            special_use: Some(SpecialUse::Trash),
            selectable: true,
        },
    ];
    let resolved = resolve_folder_mappings(&acct_id, ProviderKind::Custom, &discovered, &HashMap::new());
    let trash = resolved
        .iter()
        .find(|m| m.standard_folder == StandardFolder::Trash)
        .expect("Trash mapped via SpecialUse");
    assert_eq!(trash.remote_folder_name, "Archive");
    assert_eq!(trash.source, FolderMappingSource::SpecialUse);
    assert!(
        resolved
            .iter()
            .all(|m| m.standard_folder != StandardFolder::Archive),
        "PresetFallback must not steal \\Trash mailbox"
    );

    // 2. HTML-only message strips <style>/<script>/tags for preview snippet + nested dotted section paths.
    let now_ms = Timestamp::now().as_millisecond();
    let html_and_nested = concat!(
        "From: bob@example.com\r\n",
        "Subject: HTML & Nested\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"outer\"\r\n\r\n",
        "--outer\r\n",
        "Content-Type: multipart/alternative; boundary=\"inner\"\r\n\r\n",
        "--inner\r\n",
        "Content-Type: text/html; charset=utf-8\r\n\r\n",
        "<html><head><style>body { color: red; }</style><script>alert(1)</script></head>\
         <body><p>Hello &amp; <b>world</b>&nbsp;!</p></body></html>\r\n",
        "--inner\r\n",
        "Content-Type: application/pdf; name=\"inner.pdf\"\r\n",
        "Content-Disposition: attachment; filename=\"inner.pdf\"\r\n",
        "Content-Transfer-Encoding: base64\r\n\r\n",
        "JVBERi0xLjQ=\r\n",
        "--inner--\r\n",
        "--outer\r\n",
        "Content-Type: message/rfc822\r\n",
        "Content-Disposition: attachment; filename=\"fwd.eml\"\r\n\r\n",
        "From: c@example.com\r\nSubject: Inner\r\n\r\nInner body\r\n",
        "--outer--\r\n"
    );
    let parsed = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 1,
            internal_date_ms: Some(now_ms),
            size_bytes: html_and_nested.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: html_and_nested.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert_eq!(parsed.snippet, "Hello & world !");
    let pdf = parsed
        .attachments
        .iter()
        .find(|a| a.filename == "inner.pdf")
        .expect("nested pdf");
    assert_eq!(pdf.imap_section.as_deref(), Some("1.2"));
    let fwd = parsed
        .attachments
        .iter()
        .find(|a| a.mime_type.eq_ignore_ascii_case("message/rfc822"))
        .expect("nested rfc822");
    assert_eq!(fwd.imap_section.as_deref(), Some("2"));
    assert!(fwd.size_bytes > 0, "PartKind::Message must populate size_bytes");
}

#[tokio::test]
async fn manual_boot_pauses_without_imap_and_idle_backoff_remove_and_cred_recovery_work() {
    use crate::domain::UpdateAccountConnectionRequest;

    // 1. Account configured with SyncInterval::Manual boots without opening IMAP, emits ManualPaused,
    //    and resumes cleanly on manual_sync.
    let (root1, paths1) = temp_paths("manual-boot");
    paths1.ensure_protected_dirs().expect("dirs");
    let acct_manual = AccountId::new_v7();
    let ident_manual = crate::domain::SenderIdentityId::new_v7();
    {
        let conn = SyncConnection::open(paths1.db_path()).expect("seed manual db");
        conn.execute_batch(MIGRATION_0001_INIT).expect("v1");
        conn.execute_batch("PRAGMA user_version = 1;").expect("v1");
        conn.execute(
            "INSERT INTO accounts (
                account_id, display_name, provider_kind,
                imap_host, imap_port, imap_tls_mode, imap_username,
                smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                created_at, created_at_ms, updated_at, updated_at_ms
            ) VALUES (?1, 'Manual', 'custom', 'imap.example.com', 993, 'implicit_tls', 'u',
                      'smtp.example.com', 587, 'required_starttls', 'u', 0, 'sender_identity',
                      'manual', 1, '2026-01-01T00:00:00Z', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![acct_manual.as_str()],
        )
        .expect("insert manual account");
        conn.execute(
            "INSERT INTO sender_identities (identity_id, account_id, display_name, email_address, is_default, created_at, created_at_ms)
             VALUES (?1, ?2, 'Manual', 'm@example.com', 1, '2026-01-01T00:00:00Z', 1)",
            rusqlite::params![ident_manual.as_str(), acct_manual.as_str()],
        )
        .expect("insert identity");
    }
    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 1,
            special_use: None,
            messages: Vec::new(),
        },
    );
    let imap_manual = Arc::new(MockImapBackend::new(MockImapState {
        folders: folders.clone(),
        supports_idle: true,
        ..Default::default()
    }));
    let creds1 = Arc::new(InMemoryCredentialStore::default());
    creds1
        .set(&acct_manual, CredentialSlot::ImapPass, &SecretString::new("pw"))
        .unwrap();
    let core1 = CoreHandle::boot_with_ports_hook_and_timing(
        paths1.clone(),
        creds1,
        Arc::clone(&imap_manual) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        SyncTimingConfig {
            initial_backoff: Duration::from_millis(15),
            max_backoff: Duration::from_millis(60),
            max_idle_cycle: Duration::from_millis(40),
            poll_override: Some(Duration::from_millis(50)),
        },
    )
    .await
    .expect("boot manual");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(
        imap_manual.state.lock().unwrap().session_opens,
        0,
        "Manual account must not open IMAP on startup"
    );
    core1.manual_sync(Some(acct_manual.clone())).await.expect("manual sync");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while imap_manual.state.lock().unwrap().session_opens == 0
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(imap_manual.state.lock().unwrap().session_opens, 1);

    // Confirm remove stops live worker cleanly.
    core1
        .confirm_remove_account(&acct_manual)
        .await
        .expect("remove manual account");
    assert!(
        core1
            .sync_supervisor()
            .socket_permits_snapshot(&acct_manual)
            .await
            .is_none(),
        "worker must be stopped and removed"
    );
    core1.shutdown().await.expect("shutdown 1");
    let _ = std::fs::remove_dir_all(&root1);

    // 2. IDLE cycling + transient failure backoff + manual_sync reset + MissingCredentials recovery via update_account_connection.
    struct FlakyImap {
        fail_remaining: AtomicUsize,
        opens: AtomicUsize,
        inner: MockImapBackend,
    }
    impl ImapBackend for FlakyImap {
        fn supports_sync(&self) -> bool {
            true
        }
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async { Ok(()) })
        }
        fn open_sync_session<'a>(
            &'a self,
            params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<Box<dyn ImapSyncSession>, CoreError>> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            if self
                .fail_remaining
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |v| v.checked_sub(1))
                .is_ok()
            {
                return Box::pin(async {
                    Err(CoreError::ConnectionFailed {
                        host: String::from("imap.example.com"),
                        port: 993,
                        reason: "transient_fail",
                    })
                });
            }
            self.inner.open_sync_session(params)
        }
    }

    let (root2, paths2) = temp_paths("flaky-and-recover");
    let flaky = Arc::new(FlakyImap {
        fail_remaining: AtomicUsize::new(1),
        opens: AtomicUsize::new(0),
        inner: MockImapBackend::new(MockImapState {
            folders,
            supports_idle: true,
            ..Default::default()
        }),
    });
    let creds2 = Arc::new(InMemoryCredentialStore::default());
    let core2 = CoreHandle::boot_with_ports_hook_and_timing(
        paths2.clone(),
        Arc::clone(&creds2) as Arc<dyn CredentialStore>,
        Arc::clone(&flaky) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        SyncTimingConfig {
            initial_backoff: Duration::from_secs(10),
            max_backoff: Duration::from_secs(60),
            max_idle_cycle: Duration::from_millis(35),
            poll_override: None,
        },
    )
    .await
    .expect("boot core2");

    let mut refresh_rx = core2.subscribe_refresh();
    let acct2 = core2
        .add_account(sample_add_request())
        .await
        .expect("add acct2");

    // Wait for first transient failure -> Offline status.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_offline = false;
    while !saw_offline && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(s))) =
            tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await
            && s.account_id == acct2.account_id
            && s.connectivity == SyncConnectivity::Offline
            && !s.missing_credentials
        {
            saw_offline = true;
        }
    }
    assert!(saw_offline, "transient error must enter Offline backoff");

    // manual_sync resets the 10s backoff immediately and succeeds -> enters IDLE cycling.
    core2.manual_sync(Some(acct2.account_id.clone())).await.expect("manual reset");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_online = false;
    while !saw_online && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(s))) =
            tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await
            && s.account_id == acct2.account_id
            && s.connectivity == SyncConnectivity::Online
        {
            saw_online = true;
        }
    }
    assert!(saw_online, "manual_sync must reset backoff and reach Online");

    // Let IDLE cycle at least once (35ms max_idle_cycle).
    let opens_before_cycle = flaky.opens.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(90)).await;
    assert!(
        flaky.opens.load(Ordering::SeqCst) > opens_before_cycle,
        "IDLE cycle elapsed must trigger re-sync"
    );

    // Delete ImapPass -> next sync pauses with missing_credentials, then update_account_connection wakes it!
    creds2
        .delete(&acct2.account_id, CredentialSlot::ImapPass)
        .expect("delete imap pass");
    // Drain any buffered IDLE cycle status events before waiting for MissingCredentials.
    while refresh_rx.try_recv().is_ok() {}
    core2.manual_sync(Some(acct2.account_id.clone())).await.expect("trigger missing");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut saw_missing = false;
    while !saw_missing && tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await {
            Ok(Ok(RefreshSignal::SyncStatusChanged(s)))
                if s.account_id == acct2.account_id && s.missing_credentials =>
            {
                saw_missing = true;
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
            _ => {}
        }
    }
    assert!(saw_missing, "must pause on MissingCredentials");

    core2
        .update_account_connection(UpdateAccountConnectionRequest {
            account_id: acct2.account_id.clone(),
            provider_kind: ProviderKind::Custom,
            display_name: String::from("Work"),
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("alice@example.com"),
            imap_password: Some(SecretString::new("restored-imap")),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("alice@example.com"),
            smtp_password: None,
        })
        .await
        .expect("update connection restores credentials");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut recovered = false;
    while !recovered && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(RefreshSignal::SyncStatusChanged(s))) =
            tokio::time::timeout(Duration::from_millis(200), refresh_rx.recv()).await
            && s.account_id == acct2.account_id
            && s.connectivity == SyncConnectivity::Online
            && !s.missing_credentials
        {
            recovered = true;
        }
    }
    assert!(recovered, "update_account_connection must wake MissingCredentials-paused worker");

    core2.shutdown().await.expect("shutdown 2");
    let _ = std::fs::remove_dir_all(&root2);
}

#[tokio::test]
async fn headers_only_upgrade_uidvalidity_reset_and_thread_aggregates_on_remap_work() {
    let (root, paths) = temp_paths("upgrade-uidv-agg");
    let now_ms = Timestamp::now().as_millisecond();
    let ten_days_ago = now_ms - 10 * 24 * 60 * 60 * 1000;

    let store = crate::store::SqliteStore::open(paths.clone())
        .await
        .expect("open store");
    let acct_id = AccountId::new_v7();
    store
        .insert_account_with_default_identity(crate::store::NewAccountRecord {
            account_id: acct_id.clone(),
            default_identity_id: crate::domain::SenderIdentityId::new_v7(),
            display_name: String::from("T"),
            identity_display_name: String::from("T"),
            from_email: String::from("t@example.com"),
            provider_kind: ProviderKind::Custom,
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("t"),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 587,
            smtp_tls_mode: TlsMode::RequiredStartTls,
            smtp_username: String::from("t"),
            auto_saves_sent: false,
            envelope_from_mode: crate::domain::EnvelopeFromMode::SenderIdentity,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
        })
        .await
        .expect("insert acct");

    // 1. Ingest HeadersOnly message (UID 50), then upgrade HeadersOnly -> Cached with attachment + inline blob.
    let raw_hdr = b"From: a@example.com\r\nMessage-ID: <u50@example.com>\r\nSubject: UpgradeMe\r\n\r\n";
    let hdr_msg = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 10,
            uid: 50,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: 1024,
            is_unread: true,
            is_starred: false,
            bodystructure_json: Some(String::from("(\"MIXED\")")),
            raw_bytes: raw_hdr.to_vec(),
            header_only: true,
        },
        now_ms,
    );
    let original_msg_id = hdr_msg.message_id.clone();
    store
        .ingest_parsed_messages(&acct_id, vec![hdr_msg])
        .await
        .expect("ingest hdr");

    let full_raw = concat!(
        "From: a@example.com\r\n",
        "Message-ID: <u50@example.com>\r\n",
        "Subject: UpgradeMe\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: multipart/mixed; boundary=\"m\"\r\n\r\n",
        "--m\r\nContent-Type: text/plain\r\n\r\nUpgraded body\r\n",
        "--m\r\nContent-Type: image/png; name=\"i.png\"\r\nContent-ID: <i@cid>\r\nContent-Disposition: inline\r\nContent-Transfer-Encoding: base64\r\n\r\niVBORw0KGgo=\r\n",
        "--m--\r\n"
    );
    let full_msg = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 10,
            uid: 50,
            internal_date_ms: Some(ten_days_ago),
            size_bytes: full_raw.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: full_raw.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    let existing = store
        .lookup_existing_messages_by_uid(&acct_id, "INBOX", 10, &[50])
        .await
        .expect("lookup");
    assert_eq!(existing.get(&50), Some(&(original_msg_id.clone(), BodyState::HeadersOnly)));
    let inline_uuid = full_msg.attachments[0].blob_uuid.clone().expect("uuid");
    paths
        .write_blob_atomic(
            &acct_id,
            &original_msg_id,
            &inline_uuid,
            full_msg.attachments[0].inline_bytes.as_ref().unwrap(),
        )
        .expect("write blob under original_msg_id");
    store
        .ingest_parsed_messages(&acct_id, vec![full_msg])
        .await
        .expect("upgrade to cached");

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (state, att_count): (String, i64) = conn
            .query_row(
                "SELECT m.body_state, (SELECT COUNT(*) FROM attachments a WHERE a.message_id = m.message_id) \
                 FROM messages m WHERE m.message_id = ?1",
                rusqlite::params![original_msg_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(state, "Cached");
        assert_eq!(att_count, 1, "HeadersOnly -> Cached upgrade must insert attachments");
    }

    // 2. Thread aggregates exclude Trash when non-disposal message exists, and recompute on remap clear.
    let trash_reply = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Trash,
            remote_folder_name: String::from("Trash"),
            uidvalidity: 20,
            uid: 1,
            internal_date_ms: Some(ten_days_ago + 5000),
            size_bytes: 128,
            is_unread: false,
            is_starred: true,
            bodystructure_json: None,
            raw_bytes: b"From: b@example.com\r\nMessage-ID: <t1@example.com>\r\nIn-Reply-To: <u50@example.com>\r\nSubject: Re: UpgradeMe\r\n\r\nTrashed\r\n".to_vec(),
            header_only: false,
        },
        now_ms,
    );
    let sent_reply = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Sent,
            remote_folder_name: String::from("SentOld"),
            uidvalidity: 30,
            uid: 1,
            internal_date_ms: Some(ten_days_ago + 9000),
            size_bytes: 128,
            is_unread: false,
            is_starred: true,
            bodystructure_json: None,
            raw_bytes: b"From: t@example.com\r\nMessage-ID: <s1@example.com>\r\nIn-Reply-To: <u50@example.com>\r\nSubject: Re: UpgradeMe\r\n\r\nSent reply\r\n".to_vec(),
            header_only: false,
        },
        now_ms,
    );
    store
        .ingest_parsed_messages(&acct_id, vec![trash_reply, sent_reply])
        .await
        .expect("ingest replies");

    // Non-disposal message_count = 2 (INBOX + SentOld), starred = 1 (from SentOld, not Trash).
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (msg_count, is_starred): (i64, i64) = conn
            .query_row(
                "SELECT message_count, is_starred FROM threads WHERE account_id = ?1",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(msg_count, 2);
        assert_eq!(is_starred, 1);
    }

    // Clear SentOld (e.g., on remap or UIDVALIDITY reset) -> surviving thread must recompute to count=1, is_starred=0.
    store
        .clear_folder_messages_for_uidvalidity_reset(&acct_id, "SentOld")
        .await
        .expect("clear SentOld");
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (msg_count, is_starred): (i64, i64) = conn
            .query_row(
                "SELECT message_count, is_starred FROM threads WHERE account_id = ?1",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(msg_count, 1, "surviving thread must recompute message_count");
        assert_eq!(is_starred, 0, "surviving thread must recompute is_starred");
    }

    // 3. UIDVALIDITY reset overwrites last_synced_uid directly (None for empty mailbox, no COALESCE).
    store
        .persist_folder_discovery(
            &acct_id,
            ProviderKind::Custom,
            vec![RemoteMailbox {
                name: String::from("INBOX"),
                special_use: None,
                selectable: true,
            }],
        )
        .await
        .expect("persist discovery");
    store
        .update_folder_sync_cursor(&acct_id, StandardFolder::Inbox, 10, Some(50), false)
        .await
        .expect("set cursor 50");
    store
        .update_folder_sync_cursor(&acct_id, StandardFolder::Inbox, 11, None, true)
        .await
        .expect("uidvalidity reset clears cursor");
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let (uv, last_uid): (u32, Option<u32>) = conn
            .query_row(
                "SELECT uidvalidity, last_synced_uid FROM folder_mappings WHERE account_id = ?1 AND standard_folder = 'inbox'",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(uv, 11);
        assert_eq!(last_uid, None, "UIDVALIDITY reset to empty mailbox must clear last_synced_uid");
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn html_snippet_stripper_handles_multibyte_utf8_after_lt_and_amp() {
    let now_ms = Timestamp::now().as_millisecond();
    let raw_html_email = concat!(
        "From: alice@example.com\r\n",
        "To: bob@example.com\r\n",
        "Subject: UTF-8 HTML\r\n",
        "Message-ID: <utf8-html@example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/html; charset=utf-8\r\n",
        "\r\n",
        "<style>body{color:red}</style><日本語>Hello &日本語 & café &amp; world</日本語>",
    );
    let parsed = parse_imap_message(
        &RawImapMessage {
            standard_folder: StandardFolder::Inbox,
            remote_folder_name: String::from("INBOX"),
            uidvalidity: 1,
            uid: 1,
            internal_date_ms: Some(now_ms),
            size_bytes: raw_html_email.len() as u64,
            is_unread: true,
            is_starred: false,
            bodystructure_json: None,
            raw_bytes: raw_html_email.as_bytes().to_vec(),
            header_only: false,
        },
        now_ms,
    );
    assert!(
        !parsed.snippet.contains("color:red"),
        "style block must be stripped: {}",
        parsed.snippet
    );
    assert!(
        parsed.snippet.contains("Hello &日本語 & café & world"),
        "multibyte UTF-8 text and entities must decode without panic: {}",
        parsed.snippet
    );
}

#[tokio::test]
async fn worker_uidvalidity_rotation_hot_reload_sync_interval_and_manual_error_pause_work() {
    let (root, paths) = temp_paths("worker-uv-hotreload-manual");
    let creds = Arc::new(InMemoryCredentialStore::default());
    let now_ms = Timestamp::now().as_millisecond();
    let old_raw = b"From: a@example.com\r\nSubject: Old Epoch\r\nMessage-ID: <old-epoch@example.com>\r\n\r\nOld body";

    let mut folders = HashMap::new();
    folders.insert(
        String::from("INBOX"),
        MockFolder {
            uidvalidity: 100,
            special_use: None,
            messages: vec![MockMessage {
                uid: 50,
                internal_date_ms: now_ms - 1_000,
                size_bytes: old_raw.len() as u64,
                is_unread: true,
                is_starred: false,
                bodystructure: String::from("TEXT/PLAIN"),
                header_bytes: old_raw.to_vec(),
                rfc822_bytes: old_raw.to_vec(),
            }],
        },
    );
    let imap = Arc::new(MockImapBackend::new(MockImapState {
        folders,
        supports_idle: true,
        ..Default::default()
    }));

    let timing = SyncTimingConfig {
        initial_backoff: Duration::from_millis(25),
        max_backoff: Duration::from_millis(50),
        max_idle_cycle: Duration::from_secs(5),
        poll_override: Some(Duration::from_millis(60)),
    };

    let core = CoreHandle::boot_with_ports_hook_and_timing(
        paths.clone(),
        Arc::clone(&creds) as Arc<dyn CredentialStore>,
        Arc::clone(&imap) as Arc<dyn ImapBackend>,
        Arc::new(OkSmtpBackend),
        Arc::new(NoopAccountRemovalHook),
        timing,
    )
    .await
    .expect("boot core");
    let mut refresh_rx = core.subscribe_refresh();

    let acct = core
        .add_account(sample_add_request())
        .await
        .expect("add account");
    let acct_id = acct.account_id.clone();

    // 1. Wait for initial sync, then switch to Manual -> ManualPaused.
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.initial_sync_completed
            {
                break;
            }
        }
    })
    .await
    .expect("initial sync completed");

    core.update_account_preferences(
        &acct_id,
        AccountPreferenceUpdate::SetSyncInterval {
            sync_interval: SyncInterval::Manual,
        },
    )
    .await
    .expect("switch to Manual");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.connectivity == SyncConnectivity::ManualPaused
            {
                break;
            }
        }
    })
    .await
    .expect("worker hot-reloads into ManualPaused");

    // 2. While Manual, simulate transient IMAP failure on ManualSync: must emit Offline and NOT retry in background.
    imap.state.lock().unwrap().fail_next_opens = 10;
    let opens_before_err = imap.state.lock().unwrap().session_opens;
    core.manual_sync(Some(acct_id.clone()))
        .await
        .expect("manual sync command sent");
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.connectivity == SyncConnectivity::Offline
            {
                break;
            }
        }
    })
    .await
    .expect("Manual account emits Offline on failed ManualSync");

    tokio::time::sleep(Duration::from_millis(120)).await;
    let opens_after_err = imap.state.lock().unwrap().session_opens;
    assert_eq!(
        opens_after_err,
        opens_before_err + 1,
        "Manual account must not background-retry after failed ManualSync"
    );
    imap.state.lock().unwrap().fail_next_opens = 0;

    // 3. Rotate UIDVALIDITY (100 -> 200) with a lower UID (10 < 50), then hot-reload Manual -> Minutes5.
    let new_raw = b"From: b@example.com\r\nSubject: New Epoch\r\nMessage-ID: <new-epoch@example.com>\r\n\r\nNew body";
    {
        let mut st = imap.state.lock().unwrap();
        st.folders.insert(
            String::from("INBOX"),
            MockFolder {
                uidvalidity: 200,
                special_use: None,
                messages: vec![MockMessage {
                    uid: 10,
                    internal_date_ms: now_ms - 500,
                    size_bytes: new_raw.len() as u64,
                    is_unread: true,
                    is_starred: false,
                    bodystructure: String::from("TEXT/PLAIN"),
                    header_bytes: new_raw.to_vec(),
                    rfc822_bytes: new_raw.to_vec(),
                }],
            },
        );
    }

    core.update_account_preferences(
        &acct_id,
        AccountPreferenceUpdate::SetSyncInterval {
            sync_interval: SyncInterval::Minutes5,
        },
    )
    .await
    .expect("switch to Minutes5");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Ok(RefreshSignal::SyncStatusChanged(st)) = refresh_rx.recv().await
                && st.account_id == acct_id
                && st.connectivity == SyncConnectivity::Online
            {
                break;
            }
        }
    })
    .await
    .expect("worker hot-reloads from Manual -> Minutes5 and syncs Online");

    // Verify UIDVALIDITY rotation cleared old-epoch message and ingested lower UID 10 in epoch 200.
    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let rfc_ids: Vec<String> = conn
            .prepare("SELECT rfc_message_id FROM messages WHERE account_id = ?1")
            .unwrap()
            .query_map(rusqlite::params![acct_id.as_str()], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            rfc_ids,
            vec![String::from("new-epoch@example.com")],
            "stale epoch message must be cleared and lower UID ingested"
        );
        let (uv, last_uid): (u32, Option<u32>) = conn
            .query_row(
                "SELECT uidvalidity, last_synced_uid FROM folder_mappings WHERE account_id = ?1 AND standard_folder = 'inbox'",
                rusqlite::params![acct_id.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(uv, 200);
        assert_eq!(last_uid, Some(10));
    }

    core.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn references_json_only_late_parent_merge_and_duplicate_root_rfc_message_id_work() {
    let (root, paths) = temp_paths("refs-json-and-dup-root");
    let store = crate::store::SqliteStore::open(paths.clone())
        .await
        .expect("open store");
    let now_ms = Timestamp::now().as_millisecond();

    let acct_id = AccountId::new_v7();
    store
        .insert_account_with_default_identity(crate::store::NewAccountRecord {
            account_id: acct_id.clone(),
            default_identity_id: crate::domain::SenderIdentityId::new_v7(),
            display_name: String::from("Refs"),
            identity_display_name: String::from("Refs"),
            from_email: String::from("refs@example.com"),
            provider_kind: ProviderKind::Custom,
            imap_host: String::from("imap.example.com"),
            imap_port: 993,
            imap_tls_mode: TlsMode::ImplicitTls,
            imap_username: String::from("refs@example.com"),
            smtp_host: String::from("smtp.example.com"),
            smtp_port: 465,
            smtp_tls_mode: TlsMode::ImplicitTls,
            smtp_username: String::from("refs@example.com"),
            auto_saves_sent: false,
            envelope_from_mode: crate::domain::EnvelopeFromMode::SenderIdentity,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
        })
        .await
        .expect("insert account");

    // 1. Two descendants whose In-Reply-To points to different intermediates (not the root),
    //    referencing the root ONLY via `References` with LIKE metacharacters `_` and `%`.
    let raw_desc_1 = b"From: a@example.com\r\nSubject: Re: Deep\r\nMessage-ID: <desc1@example.com>\r\nIn-Reply-To: <mid1@example.com>\r\nReferences: <root_100%@example.com> <mid1@example.com>\r\n\r\nDesc 1";
    let raw_desc_2 = b"From: b@example.com\r\nSubject: Re: Deep\r\nMessage-ID: <desc2@example.com>\r\nIn-Reply-To: <mid2@example.com>\r\nReferences: <root_100%@example.com> <mid2@example.com>\r\n\r\nDesc 2";
    // Decoy message with similar-looking ID that must NOT match unescaped LIKE wildcards.
    let raw_decoy = b"From: c@example.com\r\nSubject: Decoy\r\nMessage-ID: <decoy@example.com>\r\nReferences: <rootX100ZZ@example.com>\r\n\r\nDecoy";
    let raw_root = b"From: r@example.com\r\nSubject: Deep\r\nMessage-ID: <root_100%@example.com>\r\n\r\nRoot";

    let parse_msg = |sf: StandardFolder, remote: &str, uid: u32, raw: &[u8]| {
        parse_imap_message(
            &RawImapMessage {
                standard_folder: sf,
                remote_folder_name: String::from(remote),
                uidvalidity: 1,
                uid,
                internal_date_ms: Some(now_ms),
                size_bytes: raw.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure_json: None,
                raw_bytes: raw.to_vec(),
                header_only: false,
            },
            now_ms,
        )
    };

    store
        .ingest_parsed_messages(
            &acct_id,
            vec![
                parse_msg(StandardFolder::Inbox, "INBOX", 1, raw_desc_1),
                parse_msg(StandardFolder::Inbox, "INBOX", 2, raw_desc_2),
                parse_msg(StandardFolder::Inbox, "INBOX", 3, raw_decoy),
            ],
        )
        .await
        .expect("ingest descendants and decoy");

    // Ingest late-arriving root: must merge desc1 + desc2 via references_json, NOT decoy.
    store
        .ingest_parsed_messages(&acct_id, vec![parse_msg(StandardFolder::Inbox, "INBOX", 4, raw_root)])
        .await
        .expect("ingest late root");

    // 2. Duplicate standalone root email in two mapped folders (INBOX + Archive) with identical rfc_message_id.
    let raw_standalone = b"From: s@example.com\r\nSubject: Standalone\r\nMessage-ID: <solo@example.com>\r\n\r\nSolo";
    store
        .ingest_parsed_messages(
            &acct_id,
            vec![
                parse_msg(StandardFolder::Inbox, "INBOX", 10, raw_standalone),
                parse_msg(StandardFolder::Archive, "Archive", 10, raw_standalone),
            ],
        )
        .await
        .expect("ingest duplicate root across folders");

    {
        let conn = SyncConnection::open(paths.db_path()).expect("open db");
        let merged_tids: Vec<String> = conn
            .prepare(
                "SELECT DISTINCT thread_id FROM messages \
                 WHERE rfc_message_id IN ('desc1@example.com', 'desc2@example.com', 'root_100%@example.com')",
            )
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(merged_tids.len(), 1, "desc1, desc2, and late root must share one thread");

        let decoy_tid: String = conn
            .query_row(
                "SELECT thread_id FROM messages WHERE rfc_message_id = 'decoy@example.com'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_ne!(
            decoy_tid, merged_tids[0],
            "decoy with similar LIKE pattern must not merge into root_100% thread"
        );

        let solo_tids: Vec<String> = conn
            .prepare("SELECT DISTINCT thread_id FROM messages WHERE rfc_message_id = 'solo@example.com'")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            solo_tids.len(),
            1,
            "duplicate standalone root across INBOX and Archive must share one thread"
        );
    }

    store.shutdown().await.expect("shutdown");
    let _ = std::fs::remove_dir_all(&root);
}
