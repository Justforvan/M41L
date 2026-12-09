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
    let root = std::env::temp_dir().join(format!("m41l-sync-test-{tag}-{}", uuid::Uuid::new_v4()));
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
    supports_move: bool,
    supports_uidplus: bool,
    session_opens: usize,
    fail_next_opens: usize,
    /// Applies the next N moves remotely, then fails the response (lost-connection-after-MOVE).
    fail_next_moves: usize,
    /// Rejects the next N `UID MOVE` / `UID COPY` commands with `imap_command_rejected`.
    reject_next_moves: usize,
    /// Rejects the next N `UID STORE` commands with `imap_command_rejected`.
    reject_next_stores: usize,
    /// Rejects the next N `UID EXPUNGE` commands with `imap_command_rejected`.
    reject_next_expunges: usize,
    /// Rejects the next N `APPEND` commands with `imap_command_rejected`.
    reject_next_appends: usize,
    fetch_rfc822_uids: Vec<u32>,
    fetch_header_uids: Vec<u32>,
    /// Per-folder next UID override (defaults to `max(uid) + 1`).
    uidnext: HashMap<String, u32>,
    /// `(folder, uid)` pairs carrying `\Deleted`.
    deleted: HashSet<(String, u32)>,
    /// Replay command log (`SELECT`, `EXAMINE`, `UID STORE`, `UID MOVE`, ...).
    ops_log: Vec<String>,
    /// Makes `SEARCH HEADER Message-ID` return nothing (unresolved destination UID).
    hide_header_search: bool,
    /// Fails `SEARCH HEADER Message-ID` with a connection error.
    fail_header_search: bool,
    /// Gmail-like `UID MOVE` / `UID COPY`: removes from source without appending a duplicate if
    /// destination already carries a message with the same Message-ID (case-insensitive).
    dedup_move_into_dest: bool,
    /// Simulates RFC 3501 substring matching on `SEARCH HEADER Message-ID`.
    substring_header_search: bool,
    /// Folder names for which `UID SEARCH ALL` returns empty even when `EXISTS > 0`.
    empty_search_all_folders: HashSet<String>,
    /// Folder names for which `EXAMINE`/`SELECT` fails with `folder_not_found`.
    fail_select_folders: HashSet<String>,
    /// Remaining count of `EXAMINE`/`SELECT` failures per folder name (case-insensitive).
    fail_next_selects: HashMap<String, usize>,
}

impl MockImapState {
    fn folder_key(&self, name: &str) -> Option<String> {
        self.folders
            .keys()
            .find(|k| k.eq_ignore_ascii_case(name))
            .cloned()
    }

    fn append_copy(&mut self, dest: &str, mut msg: MockMessage) -> Option<u32> {
        let key = self.folder_key(dest)?;
        let folder = self.folders.get_mut(&key)?;
        let max_uid = folder.messages.iter().map(|m| m.uid).max().unwrap_or(0);
        let next = self
            .uidnext
            .get(&key)
            .copied()
            .unwrap_or(0)
            .max(max_uid + 1);
        self.uidnext.insert(key, next + 1);
        msg.uid = next;
        folder.messages.push(msg);
        Some(next)
    }
}

fn mock_rejected() -> CoreError {
    CoreError::ConnectionFailed {
        host: String::from("mock.imap"),
        port: 993,
        reason: "imap_command_rejected",
    }
}

fn mock_header_message_id(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    text.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("Message-ID")
            .then(|| normalize_message_id(value))
            .flatten()
    })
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
            let caps = {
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
                (g.supports_idle, g.supports_move, g.supports_uidplus)
            };
            Ok(Box::new(MockImapSession {
                state,
                selected: None,
                supports_idle: caps.0,
                supports_move: caps.1,
                supports_uidplus: caps.2,
            }) as Box<dyn ImapSyncSession>)
        })
    }
}

struct MockImapSession {
    state: Arc<StdMutex<MockImapState>>,
    selected: Option<String>,
    supports_idle: bool,
    supports_move: bool,
    supports_uidplus: bool,
}

impl MockImapSession {
    fn select_inner(&mut self, name: &str, verb: &str) -> Result<SelectedMailbox, CoreError> {
        let mut g = self.state.lock().unwrap();
        g.ops_log.push(format!("{verb} {name}"));
        if let Some(remaining) = g
            .fail_next_selects
            .iter_mut()
            .find(|(f, _)| f.eq_ignore_ascii_case(name))
            .map(|(_, count)| count)
            && *remaining > 0
        {
            *remaining -= 1;
            return Err(CoreError::ConnectionFailed {
                host: String::from("mock.imap"),
                port: 993,
                reason: "folder_not_found",
            });
        }
        if g.fail_select_folders
            .iter()
            .any(|f| f.eq_ignore_ascii_case(name))
        {
            return Err(CoreError::ConnectionFailed {
                host: String::from("mock.imap"),
                port: 993,
                reason: "folder_not_found",
            });
        }
        let Some(key) = g.folder_key(name) else {
            return Err(CoreError::ConnectionFailed {
                host: String::from("mock.imap"),
                port: 993,
                reason: if verb == "SELECT" {
                    "imap_select_failed"
                } else {
                    "folder_not_found"
                },
            });
        };
        let folder = &g.folders[&key];
        let selected = SelectedMailbox {
            uidvalidity: folder.uidvalidity,
            exists: folder.messages.len() as u32,
        };
        drop(g);
        self.selected = Some(key);
        Ok(selected)
    }

    fn selected_key(&self) -> Result<String, CoreError> {
        self.selected.clone().ok_or(CoreError::ConnectionFailed {
            host: String::from("mock.imap"),
            port: 993,
            reason: "imap_no_mailbox_selected",
        })
    }

    fn take_message(&self, folder: &str, uid: u32) -> Option<MockMessage> {
        let mut g = self.state.lock().unwrap();
        let f = g.folders.get_mut(folder)?;
        let idx = f.messages.iter().position(|m| m.uid == uid)?;
        Some(f.messages.remove(idx))
    }
}

impl ImapSyncSession for MockImapSession {
    fn supports_idle(&self) -> bool {
        self.supports_idle
    }

    fn supports_move(&self) -> bool {
        self.supports_move
    }

    fn supports_uidplus(&self) -> bool {
        self.supports_uidplus
    }

    fn select_mailbox_rw<'a>(
        &'a mut self,
        name: &'a str,
    ) -> BoxFuture<'a, Result<SelectedMailbox, CoreError>> {
        Box::pin(async move { self.select_inner(name, "SELECT") })
    }

    fn uid_exists(&mut self, uid: u32) -> BoxFuture<'_, Result<bool, CoreError>> {
        Box::pin(async move {
            let key = self.selected_key()?;
            let mut g = self.state.lock().unwrap();
            g.ops_log.push(format!("UID SEARCH UID {uid}"));
            Ok(g.folders
                .get(&key)
                .is_some_and(|f| f.messages.iter().any(|m| m.uid == uid)))
        })
    }

    fn uid_store_flag(
        &mut self,
        uid: u32,
        flag: crate::net::RemoteFlag,
        add: bool,
    ) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            use crate::net::RemoteFlag;
            let key = self.selected_key()?;
            let mut g = self.state.lock().unwrap();
            let sign = if add { '+' } else { '-' };
            g.ops_log.push(format!(
                "UID STORE {uid} {sign}FLAGS.SILENT ({})",
                flag.as_imap()
            ));
            if g.reject_next_stores > 0 {
                g.reject_next_stores -= 1;
                return Err(mock_rejected());
            }
            if flag == RemoteFlag::Deleted {
                if add {
                    g.deleted.insert((key, uid));
                } else {
                    g.deleted.remove(&(key, uid));
                }
                return Ok(());
            }
            if let Some(msg) = g
                .folders
                .get_mut(&key)
                .and_then(|f| f.messages.iter_mut().find(|m| m.uid == uid))
            {
                match flag {
                    RemoteFlag::Seen => msg.is_unread = !add,
                    RemoteFlag::Flagged => msg.is_starred = add,
                    RemoteFlag::Deleted => {}
                }
            }
            Ok(())
        })
    }

    fn uid_move<'a>(&'a mut self, uid: u32, dest: &'a str) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            let key = self.selected_key()?;
            {
                let mut g = self.state.lock().unwrap();
                g.ops_log.push(format!("UID MOVE {uid} {dest}"));
                if g.reject_next_moves > 0 {
                    g.reject_next_moves -= 1;
                    return Err(mock_rejected());
                }
                if g.folder_key(dest).is_none() {
                    return Err(mock_rejected());
                }
            }
            if let Some(msg) = self.take_message(&key, uid) {
                let mut g = self.state.lock().unwrap();
                let already_present = g.dedup_move_into_dest
                    && mock_header_message_id(&msg.header_bytes).is_some_and(|src_id| {
                        g.folder_key(dest)
                            .and_then(|dk| g.folders.get(&dk))
                            .is_some_and(|f| {
                                f.messages.iter().any(|m| {
                                    mock_header_message_id(&m.header_bytes)
                                        .is_some_and(|dst_id| dst_id.eq_ignore_ascii_case(&src_id))
                                })
                            })
                    });
                if !already_present {
                    g.append_copy(dest, msg);
                }
            }
            let mut g = self.state.lock().unwrap();
            if g.fail_next_moves > 0 {
                g.fail_next_moves -= 1;
                return Err(CoreError::ConnectionFailed {
                    host: String::from("mock.imap"),
                    port: 993,
                    reason: "mock_move_response_lost",
                });
            }
            Ok(())
        })
    }

    fn uid_copy<'a>(&'a mut self, uid: u32, dest: &'a str) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            let key = self.selected_key()?;
            let mut g = self.state.lock().unwrap();
            g.ops_log.push(format!("UID COPY {uid} {dest}"));
            if g.folder_key(dest).is_none() {
                return Err(mock_rejected());
            }
            let msg = g
                .folders
                .get(&key)
                .and_then(|f| f.messages.iter().find(|m| m.uid == uid))
                .cloned();
            if let Some(msg) = msg {
                g.append_copy(dest, msg);
            }
            Ok(())
        })
    }

    fn uid_expunge(&mut self, uid: u32) -> BoxFuture<'_, Result<(), CoreError>> {
        Box::pin(async move {
            let key = self.selected_key()?;
            let mut g = self.state.lock().unwrap();
            g.ops_log.push(format!("UID EXPUNGE {uid}"));
            if g.reject_next_expunges > 0 {
                g.reject_next_expunges -= 1;
                return Err(mock_rejected());
            }
            if g.deleted.remove(&(key.clone(), uid))
                && let Some(f) = g.folders.get_mut(&key)
            {
                f.messages.retain(|m| m.uid != uid);
            }
            Ok(())
        })
    }

    fn uid_search_message_id<'a>(
        &'a mut self,
        rfc_message_id: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u32>, CoreError>> {
        Box::pin(async move {
            let key = self.selected_key()?;
            let mut g = self.state.lock().unwrap();
            let Some(quoted) = crate::net::imap_quoted_message_id(rfc_message_id) else {
                return Ok(Vec::new());
            };
            g.ops_log
                .push(format!("UID SEARCH HEADER Message-ID {quoted}"));
            if g.fail_header_search {
                return Err(mock_rejected());
            }
            if g.hide_header_search {
                return Ok(Vec::new());
            }
            let substring_mode = g.substring_header_search;
            let needle_lower = rfc_message_id.to_ascii_lowercase();
            let mut uids: Vec<u32> = g
                .folders
                .get(&key)
                .map(|f| {
                    f.messages
                        .iter()
                        .filter(|m| {
                            mock_header_message_id(&m.header_bytes).is_some_and(|id| {
                                if substring_mode {
                                    id.to_ascii_lowercase().contains(&needle_lower)
                                } else {
                                    id.eq_ignore_ascii_case(rfc_message_id)
                                }
                            })
                        })
                        .map(|m| m.uid)
                        .collect()
                })
                .unwrap_or_default();
            uids.sort_unstable();
            Ok(uids)
        })
    }

    fn append_message<'a>(
        &'a mut self,
        mailbox: &'a str,
        rfc822_bytes: &'a [u8],
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        Box::pin(async move {
            let mut g = self.state.lock().unwrap();
            g.ops_log.push(format!("APPEND {mailbox}"));
            if g.reject_next_appends > 0 {
                g.reject_next_appends -= 1;
                return Err(mock_rejected());
            }
            if g.folder_key(mailbox).is_none() {
                return Err(mock_rejected());
            }
            let header_end = rfc822_bytes
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|idx| idx + 4)
                .unwrap_or(rfc822_bytes.len());
            let header_bytes = rfc822_bytes[..header_end].to_vec();
            let now_ms = Timestamp::now().as_millisecond();
            let msg = MockMessage {
                uid: 0,
                internal_date_ms: now_ms,
                size_bytes: rfc822_bytes.len() as u64,
                is_unread: false,
                is_starred: false,
                bodystructure: String::from("(\"TEXT\" \"PLAIN\")"),
                header_bytes,
                rfc822_bytes: rfc822_bytes.to_vec(),
            };
            if g.append_copy(mailbox, msg).is_none() {
                return Err(mock_rejected());
            }
            Ok(())
        })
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
        Box::pin(async move { self.select_inner(name, "EXAMINE") })
    }

    fn uid_search_since<'a>(
        &'a mut self,
        _since_date_imap: &'a str,
    ) -> BoxFuture<'a, Result<Vec<u32>, CoreError>> {
        let state = Arc::clone(&self.state);
        let selected = self.selected.clone();
        Box::pin(async move {
            let cutoff = Timestamp::now()
                .as_millisecond()
                .saturating_sub(SYNC_WINDOW_MS);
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
            if g.empty_search_all_folders
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&name))
            {
                return Ok(Vec::new());
            }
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

    fn get(
        &self,
        account_id: &AccountId,
        _slot: CredentialSlot,
    ) -> Result<SecretString, CoreError> {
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

mod append_replay;
mod attachments;
mod fetch_body;
mod integration;
mod notifications;
mod replay;
mod replay_edge_cases;
mod unit;
mod worker_lifecycle;
