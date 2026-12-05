//! Thread detail loading, local inline `cid:` blob reading, and on-demand priority body fetching.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{CoreHandle, RefreshSignal};
use crate::credentials::CredentialSlot;
use crate::domain::{
    AccountId, FetchedBodyDetail, MessageBodyState, MessageId, StandardFolder, ThreadDetail,
    ThreadId,
};
use crate::error::CoreError;
use crate::net::ConnectionParams;
use crate::sync::ingest::{RawImapMessage, parse_imap_message_for_on_demand_body};

impl CoreHandle {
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
    ) -> Result<HashMap<String, Vec<u8>>, CoreError> {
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
            return Ok(HashMap::new());
        }

        let paths = self.paths.clone();
        let aid = account_id.clone();
        let mid = message_id.clone();
        tokio::task::spawn_blocking(move || {
            let mut out = HashMap::new();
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
}
