//! Asynchronous `CoreHandle` coordinating UI requests, lossless control events, and coalesced refreshes.

mod accounts;
mod guards;
#[cfg(test)]
mod tests;

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tokio::sync::{Mutex, broadcast, mpsc};

use self::guards::{KeyringRollbackGuard, KeyringWriteSync, SlotRestore};
use crate::credentials::{CredentialSlot, CredentialStore, WindowsCredentialStore};
use crate::domain::{
    AccountId, AccountSummary, AccountUnreadCount, AddAccountRequest, AppSnapshot,
    FetchedBodyDetail, FolderCounts, MailboxScope, MessageBodyState, MessageId, SenderIdentityId,
    StandardFolder, SyncInterval, SyncStatus, ThreadDetail, ThreadId, ThreadListPage,
    ThreadListQuery, ThreadTriageAction, TriageOutcome, validate_account_request,
};
use crate::error::CoreError;
use crate::net::{
    BoxFuture, ConnectionParams, ImapBackend, LettreSmtpBackend, RustlsImapBackend, SmtpBackend,
};
use crate::presets::preset_for;
use crate::storage_paths::AppPaths;
use crate::store::{NewAccountRecord, ReadPool, SqliteStore};
use crate::sync::ingest::{RawImapMessage, parse_imap_message_for_on_demand_body};
use crate::sync::{SyncSupervisor, SyncTimingConfig};

/// Lossless control events delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreEvent {
    SnapshotReady,
    AccountUpdated(AccountId),
    AccountRemoved(AccountId),
    ThreadMerged {
        account_id: AccountId,
        surviving_thread_id: ThreadId,
        merged_thread_ids: Vec<ThreadId>,
    },
    InitialSyncCompleted(AccountId),
}

/// Coalesced refresh signals delivered from `mail-core` to `mail-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshSignal {
    SnapshotChanged,
    MailboxUpdated(AccountId),
    SyncStatusChanged(SyncStatus),
}

/// Lifecycle hook invoked during Step 1 of `AD-3` account removal to cancel/join per-account
/// workers and drop pooled transports before deleting SQLite state and OS credentials.
pub trait AccountRemovalHook: Send + Sync {
    fn stop_and_drop_account<'a>(&'a self, account_id: &'a AccountId) -> BoxFuture<'a, ()>;

    /// Invoked after unfencing if Step 2 (SQLite DELETE) fails so stopped workers can restart.
    fn resume_account<'a>(&'a self, _account_id: &'a AccountId) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// Default no-op removal hook used before Epics 2/4 attach sync and outbox workers.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopAccountRemovalHook;

impl AccountRemovalHook for NoopAccountRemovalHook {
    fn stop_and_drop_account<'a>(&'a self, _account_id: &'a AccountId) -> BoxFuture<'a, ()> {
        Box::pin(async {})
    }
}

/// Async handle bridging `mail-ui` MVU messages with local SQLite storage, keyring, and TLS verifiers.
pub struct CoreHandle {
    paths: AppPaths,
    read_pool: ReadPool,
    store: Arc<Mutex<Option<SqliteStore>>>,
    keyring_edit_lock: Arc<Mutex<()>>,
    fenced_accounts: Arc<StdMutex<HashSet<AccountId>>>,
    removal_hook: Arc<dyn AccountRemovalHook>,
    sync_supervisor: Arc<SyncSupervisor>,
    shut_down: AtomicBool,
    credentials: Arc<dyn CredentialStore>,
    imap: Arc<dyn ImapBackend>,
    smtp: Arc<dyn SmtpBackend>,
    control_tx: mpsc::UnboundedSender<CoreEvent>,
    control_rx: Mutex<Option<mpsc::UnboundedReceiver<CoreEvent>>>,
    refresh_tx: broadcast::Sender<RefreshSignal>,
}

impl CoreHandle {
    /// Boots the local SQLite store with real Windows Credential Manager and Rustls/Lettre ports.
    pub async fn boot(paths: AppPaths) -> Result<Self, CoreError> {
        let credentials = Arc::new(WindowsCredentialStore::new()?);
        let imap = Arc::new(RustlsImapBackend::default());
        let smtp = Arc::new(LettreSmtpBackend::default());
        Self::boot_with_ports(paths, credentials, imap, smtp).await
    }

    /// Boots `CoreHandle` with caller-supplied ports for deterministic tests without OS/network side effects.
    pub async fn boot_with_ports(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        imap: Arc<dyn ImapBackend>,
        smtp: Arc<dyn SmtpBackend>,
    ) -> Result<Self, CoreError> {
        Self::boot_with_ports_and_hook(
            paths,
            credentials,
            imap,
            smtp,
            Arc::new(NoopAccountRemovalHook),
        )
        .await
    }

    /// Boots `CoreHandle` with caller-supplied ports and an `AccountRemovalHook` for lifecycle barriers.
    pub async fn boot_with_ports_and_hook(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        imap: Arc<dyn ImapBackend>,
        smtp: Arc<dyn SmtpBackend>,
        removal_hook: Arc<dyn AccountRemovalHook>,
    ) -> Result<Self, CoreError> {
        Self::boot_with_ports_hook_and_timing(
            paths,
            credentials,
            imap,
            smtp,
            removal_hook,
            SyncTimingConfig::default(),
        )
        .await
    }

    /// Boots `CoreHandle` with caller-supplied ports, removal hook, and custom sync timing (for tests).
    pub async fn boot_with_ports_hook_and_timing(
        paths: AppPaths,
        credentials: Arc<dyn CredentialStore>,
        imap: Arc<dyn ImapBackend>,
        smtp: Arc<dyn SmtpBackend>,
        removal_hook: Arc<dyn AccountRemovalHook>,
        timing: SyncTimingConfig,
    ) -> Result<Self, CoreError> {
        let store = SqliteStore::open(paths.clone()).await?;
        let _ = paths.purge_tmp_dir()?;

        // Startup orphan-blob GC against live SQLite `attachments` references.
        let referenced_blobs = store.list_referenced_blobs().await?;
        let gc_paths = paths.clone();
        let _ = tokio::task::spawn_blocking(move || gc_paths.gc_orphan_blobs(&referenced_blobs))
            .await;

        let initial_snapshot = store.load_snapshot().await?;
        let read_pool = store.read_pool().clone();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (refresh_tx, _) = broadcast::channel(128);
        let _ = control_tx.send(CoreEvent::SnapshotReady);

        let store_arc = Arc::new(Mutex::new(Some(store)));
        let keyring_edit_lock = Arc::new(Mutex::new(()));
        let sync_supervisor = Arc::new(SyncSupervisor::new(
            paths.clone(),
            Arc::clone(&store_arc),
            Arc::clone(&keyring_edit_lock),
            Arc::clone(&credentials),
            Arc::clone(&imap),
            control_tx.clone(),
            refresh_tx.clone(),
            timing,
        ));

        for acct in &initial_snapshot.accounts {
            sync_supervisor.ensure_worker(acct.account_id.clone()).await;
        }

        Ok(Self {
            paths,
            read_pool,
            store: store_arc,
            keyring_edit_lock,
            fenced_accounts: Arc::new(StdMutex::new(HashSet::new())),
            removal_hook,
            sync_supervisor,
            shut_down: AtomicBool::new(false),
            credentials,
            imap,
            smtp,
            control_tx,
            control_rx: Mutex::new(Some(control_rx)),
            refresh_tx,
        })
    }

    fn ensure_not_fenced(&self, account_id: &AccountId) -> Result<(), CoreError> {
        let guard = self
            .fenced_accounts
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.contains(account_id) {
            return Err(CoreError::Validation("Account removal in progress"));
        }
        Ok(())
    }

    /// Returns the resolved storage paths owned by this core instance.
    pub fn paths(&self) -> &AppPaths {
        &self.paths
    }

    /// Queries the current UI snapshot on the read-only SQLite pool.
    pub async fn snapshot(&self) -> Result<AppSnapshot, CoreError> {
        self.read_pool
            .read("core_snapshot", crate::store::load_snapshot_sync)
            .await
    }

    /// Queries a virtualized thread list page strictly on the read-only SQLite pool.
    pub async fn list_threads_page(
        &self,
        query: ThreadListQuery,
    ) -> Result<ThreadListPage, CoreError> {
        self.read_pool
            .read("list_threads_page", move |conn| {
                crate::store::query_thread_list_page_sync(conn, &query)
            })
            .await
    }

    /// Queries thread counts across all six canonical folders strictly on the read-only SQLite pool.
    pub async fn folder_counts(&self, scope: MailboxScope) -> Result<FolderCounts, CoreError> {
        self.read_pool
            .read("folder_counts", move |conn| {
                crate::store::query_folder_counts_sync(conn, &scope)
            })
            .await
    }

    /// Queries unread `Inbox` thread counts per account strictly on the read-only SQLite pool.
    pub async fn account_unread_counts(&self) -> Result<Vec<AccountUnreadCount>, CoreError> {
        self.read_pool
            .read(
                "account_unread_counts",
                crate::store::query_account_unread_counts_sync,
            )
            .await
    }

    /// Loads chronological thread messages strictly on the read-only SQLite pool.
    pub async fn load_thread_detail(
        &self,
        thread_id: &ThreadId,
        folder: StandardFolder,
    ) -> Result<Option<ThreadDetail>, CoreError> {
        let tid = thread_id.clone();
        self.read_pool
            .read("load_thread_detail", move |conn| {
                crate::store::load_thread_detail_sync(conn, &tid, folder)
            })
            .await
    }

    /// Loads cached local inline `cid:` raster blobs for one message strictly from local `blobs/`
    /// with junction/reparse-point verification and zero network calls.
    ///
    /// Returns a map keyed by normalized lowercased Content-ID (`cid:` and `<...>` stripped),
    /// accepting only verified raster formats (`PNG`, `JPEG`, `GIF`, `WebP`, `BMP`).
    pub async fn load_inline_cid_blobs(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
    ) -> Result<std::collections::HashMap<String, Vec<u8>>, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "load_inline_cid_blobs",
                reason: "core_shut_down",
            });
        }
        let aid = account_id.clone();
        let mid = message_id.clone();
        let attachments = self
            .read_pool
            .read("load_inline_cid_attachments", move |conn| {
                crate::store::load_inline_cid_attachments_sync(conn, &aid, &mid)
            })
            .await?;

        if attachments.is_empty() {
            return Ok(std::collections::HashMap::new());
        }

        let paths = self.paths.clone();
        let aid = account_id.clone();
        let mid = message_id.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = std::collections::HashMap::new();
            for att in attachments {
                let Some(norm_cid) = mail_render::document::normalize_cid(&att.content_id) else {
                    continue;
                };
                match paths.read_blob_verified(&aid, &mid, &att.blob_uuid) {
                    Ok(Some(bytes)) if mail_render::document::is_safe_raster_image(&bytes) => {
                        out.insert(norm_cid, bytes);
                    }
                    Ok(Some(_)) => {
                        tracing::debug!(
                            target: "mail_core::cid",
                            account_id = %aid,
                            message_id = %mid,
                            "inline_cid_non_raster_rejected"
                        );
                    }
                    Ok(None) => {}
                    Err(err) => {
                        tracing::warn!(
                            target: "mail_core::cid",
                            account_id = %aid,
                            message_id = %mid,
                            error = %err,
                            "inline_cid_blob_read_rejected"
                        );
                    }
                }
            }
            Ok(out)
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "load_inline_cid_blobs",
            reason: "blob_task_panicked",
        })?
    }

    /// Loads an uncached `HeadersOnly` message body on demand using the `1`-permit interactive
    /// priority IMAP slot, writes inline blobs via Copy-Commit-Sweep, persists `message_bodies`,
    /// `body_state = 'Cached'`, and `messages_fts` (`<= 256 KB` UTF-8) in one `BEGIN IMMEDIATE`
    /// transaction, and emits `RefreshSignal::MailboxUpdated`.
    pub async fn fetch_body(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
    ) -> Result<FetchedBodyDetail, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "fetch_body",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let initial_target = {
            let aid = account_id.clone();
            let mid = message_id.clone();
            self.read_pool
                .read("fetch_body_lookup", move |conn| {
                    crate::store::load_message_fetch_target_sync(conn, &aid, &mid)
                })
                .await?
        }
        .ok_or(CoreError::Validation("Message not found"))?;

        if initial_target.body_state == MessageBodyState::Cached {
            let body_plain = crate::store::resolve_display_body_plain(
                initial_target.raw_plain.as_deref(),
                initial_target.raw_html.as_deref(),
            );
            return Ok(FetchedBodyDetail {
                message_id: initial_target.message_id,
                body_state: MessageBodyState::Cached,
                body_plain,
                raw_plain: initial_target.raw_plain,
                raw_html: initial_target.raw_html,
                snippet: initial_target.snippet,
                has_attachments: initial_target.has_attachments,
            });
        }

        // Acquire the 1-permit interactive priority slot independent of `bg_sockets`.
        let _priority_permit = self
            .sync_supervisor
            .acquire_priority_slot(account_id)
            .await?;

        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "fetch_body",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        // Re-check cache state after acquiring the slot in case a concurrent caller cached it.
        let target = {
            let aid = account_id.clone();
            let mid = message_id.clone();
            self.read_pool
                .read("fetch_body_recheck", move |conn| {
                    crate::store::load_message_fetch_target_sync(conn, &aid, &mid)
                })
                .await?
        }
        .ok_or(CoreError::Validation("Message not found"))?;

        if target.body_state == MessageBodyState::Cached {
            let body_plain = crate::store::resolve_display_body_plain(
                target.raw_plain.as_deref(),
                target.raw_html.as_deref(),
            );
            return Ok(FetchedBodyDetail {
                message_id: target.message_id,
                body_state: MessageBodyState::Cached,
                body_plain,
                raw_plain: target.raw_plain,
                raw_html: target.raw_html,
                snippet: target.snippet,
                has_attachments: target.has_attachments,
            });
        }

        let (Some(remote_folder_name), Some(uid)) = (target.remote_folder_name, target.uid) else {
            return Err(CoreError::BodyUnavailableOffline);
        };

        let account = {
            let aid = account_id.clone();
            self.read_pool
                .read("fetch_body_account", move |conn| {
                    crate::store::load_account_summary_sync(conn, &aid)
                })
                .await?
        }
        .ok_or(CoreError::Validation("Account not found"))?;

        let imap_password = {
            let _edit_guard = self.keyring_edit_lock.lock().await;
            let creds = Arc::clone(&self.credentials);
            let aid = account_id.clone();
            tokio::task::spawn_blocking(move || creds.get(&aid, CredentialSlot::ImapPass))
                .await
                .map_err(|_| CoreError::Runtime {
                    op: "fetch_body_keyring",
                    reason: "keyring_task_panicked",
                })??
        };

        let params = ConnectionParams {
            host: account.imap_host,
            port: account.imap_port,
            tls_mode: account.imap_tls_mode,
            username: account.imap_username,
            password: imap_password,
        };

        let map_offline = |err: CoreError| match err {
            CoreError::ConnectionFailed { .. }
            | CoreError::TlsError { .. }
            | CoreError::Io { .. } => CoreError::BodyUnavailableOffline,
            other => other,
        };

        let mut session = self
            .imap
            .open_sync_session(&params)
            .await
            .map_err(map_offline)?;

        let selected = match session.select_mailbox(&remote_folder_name).await {
            Ok(sel) => sel,
            Err(err) => {
                let _ = session.logout().await;
                return Err(map_offline(err));
            }
        };

        if let Some(expected_uv) = target.uidvalidity
            && selected.uidvalidity != expected_uv
        {
            let _ = session.logout().await;
            return Err(CoreError::BodyUnavailableOffline);
        }

        let fetched = match session.uid_fetch_rfc822(&[uid]).await {
            Ok(items) => items,
            Err(err) => {
                let _ = session.logout().await;
                return Err(map_offline(err));
            }
        };
        let _ = session.logout().await;

        let Some(full) = fetched.into_iter().find(|m| m.uid == uid) else {
            return Err(CoreError::BodyUnavailableOffline);
        };

        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "fetch_body",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let now_ms = jiff::Timestamp::now().as_millisecond();
        let raw_msg = RawImapMessage {
            standard_folder: target.standard_folder,
            remote_folder_name,
            uidvalidity: selected.uidvalidity,
            uid,
            internal_date_ms: full.internal_date_ms,
            size_bytes: full.size_bytes,
            is_unread: target.is_unread,
            is_starred: target.is_starred,
            bodystructure_json: full.bodystructure_json,
            raw_bytes: full.rfc822_bytes,
            header_only: false,
        };
        let parsed = parse_imap_message_for_on_demand_body(&raw_msg, now_ms);

        // Copy-Commit-Sweep: persist inline `cid:` blobs BEFORE the SQLite `BEGIN IMMEDIATE` commit.
        let blobs_to_write: Vec<(String, Vec<u8>)> = parsed
            .attachments
            .iter()
            .filter_map(|att| {
                let uuid = att.blob_uuid.as_ref()?;
                let bytes = att.inline_bytes.as_ref()?;
                Some((uuid.clone(), bytes.clone()))
            })
            .collect();

        let written_paths = if !blobs_to_write.is_empty() {
            let paths = self.paths.clone();
            let aid = account_id.clone();
            let mid = message_id.clone();
            tokio::task::spawn_blocking(move || {
                let mut out = Vec::with_capacity(blobs_to_write.len());
                for (blob_uuid, bytes) in blobs_to_write {
                    match paths.write_blob_atomic(&aid, &mid, &blob_uuid, &bytes) {
                        Ok(path) => out.push(path),
                        Err(err) => {
                            for written in out {
                                let _ = std::fs::remove_file(written);
                            }
                            return Err(err);
                        }
                    }
                }
                Ok::<_, CoreError>(out)
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "fetch_body_write_blobs",
                reason: "blob_task_panicked",
            })??
        } else {
            Vec::new()
        };

        let persist_res = if self.shut_down.load(Ordering::SeqCst) {
            Err(CoreError::Runtime {
                op: "fetch_body",
                reason: "core_shut_down",
            })
        } else if let Err(err) = self.ensure_not_fenced(account_id) {
            Err(err)
        } else {
            let guard = self.store.lock().await;
            match guard.as_ref() {
                Some(store) => store.persist_fetched_body(account_id, message_id, parsed).await,
                None => Err(CoreError::Runtime {
                    op: "fetch_body",
                    reason: "core_shut_down",
                }),
            }
        };

        match persist_res {
            Ok(detail) => {
                let _ = self
                    .refresh_tx
                    .send(RefreshSignal::MailboxUpdated(account_id.clone()));
                Ok(detail)
            }
            Err(err) => {
                if !written_paths.is_empty() {
                    let _ = tokio::task::spawn_blocking(move || {
                        for path in written_paths {
                            let _ = std::fs::remove_file(path);
                        }
                    })
                    .await;
                }
                Err(err)
            }
        }
    }

    /// Applies an optimistic scoped thread triage action atomically in local SQLite, persists
    /// durable FIFO `pending_ops` rows, cleans expunged message blobs best-effort after commit,
    /// emits `RefreshSignal::MailboxUpdated`, and wakes `AccountWorker` if online.
    pub async fn triage_thread(
        &self,
        account_id: &AccountId,
        thread_id: &ThreadId,
        active_folder: StandardFolder,
        action: ThreadTriageAction,
    ) -> Result<TriageOutcome, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "triage_thread",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let (outcome, expunged_message_ids) = {
            let guard = self.store.lock().await;
            let Some(store) = guard.as_ref() else {
                return Err(CoreError::Runtime {
                    op: "triage_thread",
                    reason: "core_shut_down",
                });
            };
            store
                .apply_thread_triage(account_id, thread_id, active_folder, action)
                .await?
        };

        if !expunged_message_ids.is_empty() {
            let paths = self.paths.clone();
            let acct_id = account_id.clone();
            let _ = tokio::task::spawn_blocking(move || {
                for message_id in expunged_message_ids {
                    if let Err(err) = paths.purge_message_blobs(&acct_id, &message_id) {
                        tracing::warn!(
                            target: "mail_core::triage",
                            account_id = %acct_id,
                            message_id = %message_id,
                            error = %err,
                            "expunge_blob_cleanup_failed"
                        );
                    }
                }
            })
            .await;
        }

        if outcome.affected_messages > 0 {
            let _ = self
                .refresh_tx
                .send(RefreshSignal::MailboxUpdated(account_id.clone()));
        }
        if outcome.enqueued_ops > 0 {
            self.sync_supervisor.wake_account(account_id).await;
        }

        Ok(outcome)
    }

    /// Validates input, verifies live encrypted IMAP + SMTP connections, stores secrets in the
    /// keyring with partial rollback, commits SQLite atomically (rolling back keyring on DB failure
    /// or future cancellation), and notifies UI subscribers.
    pub async fn add_account(&self, req: AddAccountRequest) -> Result<AccountSummary, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "add_account",
                reason: "core_shut_down",
            });
        }
        validate_account_request(&req)?;

        let display_name = req.display_name.trim().to_owned();
        let from_email = req.from_email.trim().to_owned();
        let imap_host = req.imap_host.trim().to_owned();
        let imap_username = req.imap_username.trim().to_owned();
        let smtp_host = req.smtp_host.trim().to_owned();
        let smtp_username = req.smtp_username.trim().to_owned();
        let preset = preset_for(req.provider_kind);

        let imap_params = ConnectionParams {
            host: imap_host.clone(),
            port: req.imap_port,
            tls_mode: req.imap_tls_mode,
            username: imap_username.clone(),
            password: req.imap_password.clone(),
        };
        self.imap.verify_connection(&imap_params).await?;

        let smtp_params = ConnectionParams {
            host: smtp_host.clone(),
            port: req.smtp_port,
            tls_mode: req.smtp_tls_mode,
            username: smtp_username.clone(),
            password: req.smtp_password.clone(),
        };
        self.smtp.verify_connection(&smtp_params).await?;

        // Serialize keyring writes, SQLite commit, and rollback against shutdown.
        let edit_guard = Arc::clone(&self.keyring_edit_lock).lock_owned().await;
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "add_account",
                reason: "core_shut_down",
            });
        }

        let account_id = AccountId::new_v7();
        let identity_id = SenderIdentityId::new_v7();

        // Arm rollback guard before writing secrets so mid-write cancellation finishes CredMan cleanup before shutdown.
        let write_sync = Arc::new(KeyringWriteSync::new());
        let mut keyring_guard = KeyringRollbackGuard::new(
            Arc::clone(&self.credentials),
            account_id.clone(),
            Arc::clone(&write_sync),
            SlotRestore::delete_both(),
            Some(edit_guard),
        );

        let creds_for_write = Arc::clone(&self.credentials);
        let acct_for_write = account_id.clone();
        let write_sync_for_write = Arc::clone(&write_sync);
        let imap_pass = req.imap_password.clone();
        let smtp_pass = req.smtp_password.clone();
        let keyring_res = tokio::task::spawn_blocking(move || -> Result<(), CoreError> {
            let _op = write_sync_for_write
                .op_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if write_sync_for_write.cancelled.load(Ordering::SeqCst) {
                return Err(CoreError::Runtime {
                    op: "add_account_keyring",
                    reason: "cancelled",
                });
            }
            creds_for_write.set(&acct_for_write, CredentialSlot::ImapPass, &imap_pass)?;
            if write_sync_for_write.cancelled.load(Ordering::SeqCst) {
                let _ = creds_for_write.delete(&acct_for_write, CredentialSlot::ImapPass);
                return Err(CoreError::Runtime {
                    op: "add_account_keyring",
                    reason: "cancelled",
                });
            }
            if let Err(err) =
                creds_for_write.set(&acct_for_write, CredentialSlot::SmtpPass, &smtp_pass)
            {
                let _ = creds_for_write.delete(&acct_for_write, CredentialSlot::ImapPass);
                return Err(err);
            }
            Ok(())
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "add_account_keyring",
            reason: "keyring_task_panicked",
        })?;

        if let Err(err) = keyring_res {
            let _edit = keyring_guard.disarm();
            return Err(err);
        }

        let record = NewAccountRecord {
            account_id: account_id.clone(),
            default_identity_id: identity_id,
            display_name: display_name.clone(),
            identity_display_name: display_name,
            from_email,
            provider_kind: req.provider_kind,
            imap_host,
            imap_port: req.imap_port,
            imap_tls_mode: req.imap_tls_mode,
            imap_username,
            smtp_host,
            smtp_port: req.smtp_port,
            smtp_tls_mode: req.smtp_tls_mode,
            smtp_username,
            auto_saves_sent: preset.auto_saves_sent,
            envelope_from_mode: preset.envelope_from_mode,
            sync_interval: SyncInterval::Minutes5,
            notifications_enabled: true,
        };

        let store_guard = Arc::clone(&self.store).lock_owned().await;
        if store_guard.as_ref().is_none() {
            let edit_guard = keyring_guard.disarm();
            drop(store_guard);
            let creds_for_rollback = Arc::clone(&self.credentials);
            let acct_for_rollback = account_id;
            let _ = tokio::task::spawn_blocking(move || {
                let _ = creds_for_rollback.delete(&acct_for_rollback, CredentialSlot::ImapPass);
                let _ = creds_for_rollback.delete(&acct_for_rollback, CredentialSlot::SmtpPass);
                drop(edit_guard);
            })
            .await;
            return Err(CoreError::Runtime {
                op: "add_account",
                reason: "core_shut_down",
            });
        }

        // Run SQLite commit and keyring reconciliation in an uncancelled task holding edit_guard.
        let edit_guard = keyring_guard.disarm();
        let creds_for_commit = Arc::clone(&self.credentials);
        let refresh_tx = self.refresh_tx.clone();
        let sync_supervisor = Arc::clone(&self.sync_supervisor);
        let provider_kind = req.provider_kind;
        let commit_task = tokio::spawn(async move {
            let db_result = match store_guard.as_ref() {
                Some(store) => store.insert_account_with_default_identity(record).await,
                None => Err(CoreError::Runtime {
                    op: "add_account",
                    reason: "core_shut_down",
                }),
            };

            match db_result {
                Ok(summary) => {
                    drop(store_guard);
                    tracing::info!(
                        target: "mail_core::accounts",
                        account_id = %account_id,
                        provider = provider_kind.as_db_str(),
                        "account_added"
                    );
                    sync_supervisor.ensure_worker(summary.account_id.clone()).await;
                    let _ = refresh_tx.send(RefreshSignal::SnapshotChanged);
                    drop(edit_guard);
                    Ok(summary)
                }
                Err(db_err) => {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = creds_for_commit.delete(&account_id, CredentialSlot::ImapPass);
                        let _ = creds_for_commit.delete(&account_id, CredentialSlot::SmtpPass);
                    })
                    .await;
                    drop(store_guard);
                    drop(edit_guard);
                    Err(db_err)
                }
            }
        });

        commit_task.await.map_err(|_| CoreError::Runtime {
            op: "add_account",
            reason: "commit_task_panicked",
        })?
    }

    /// Claims the lossless control-event receiver for the UI subscription.
    pub async fn take_control_receiver(&self) -> Option<mpsc::UnboundedReceiver<CoreEvent>> {
        self.control_rx.lock().await.take()
    }

    /// Subscribes to coalesced refresh notifications.
    pub fn subscribe_refresh(&self) -> broadcast::Receiver<RefreshSignal> {
        self.refresh_tx.subscribe()
    }

    /// Emits a coalesced refresh signal to active UI subscribers.
    pub fn notify_refresh(&self, signal: RefreshSignal) {
        let _ = self.refresh_tx.send(signal);
    }

    /// Triggers an immediate manual sync for one account or all active accounts (`None`),
    /// resetting backoff and coalescing cleanly with any in-flight sync.
    pub async fn manual_sync(&self, account_id: Option<AccountId>) -> Result<(), CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "manual_sync",
                reason: "core_shut_down",
            });
        }
        if let Some(id) = account_id.as_ref() {
            self.ensure_not_fenced(id)?;
        }
        self.sync_supervisor
            .trigger_manual_sync(account_id.as_ref())
            .await;
        Ok(())
    }

    /// Returns a reference to the `SyncSupervisor` (for interactive priority slot coordination).
    pub fn sync_supervisor(&self) -> &Arc<SyncSupervisor> {
        &self.sync_supervisor
    }

    /// Gracefully stops sync workers, checkpoints SQLite WAL (`TRUNCATE`), closes handles, and cleans `tmp/`.
    pub async fn shutdown(&self) -> Result<(), CoreError> {
        let _edit_lock = self.keyring_edit_lock.lock().await;
        self.shut_down.store(true, Ordering::SeqCst);
        self.sync_supervisor.shutdown_all().await;
        let mut guard = self.store.lock().await;
        let _ = self.control_tx.is_closed();
        match guard.take() {
            Some(store) => store.shutdown().await,
            None => Ok(()),
        }
    }
}
