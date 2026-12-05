//! On-demand attachment download, safe-open allowlist enforcement, and MotW export/save facade.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use mail_render::attachments::{
    AttachmentSafety, classify_attachment, sanitize_attachment_filename,
};

use super::{CoreHandle, RefreshSignal};
use crate::credentials::CredentialSlot;
use crate::domain::{AccountId, AttachmentBlobState, AttachmentId, MessageId};
use crate::error::CoreError;
use crate::net::ConnectionParams;
use crate::storage_paths::AppPaths;
use crate::store::AttachmentFetchTarget;
use crate::sync::ingest::extract_attachment_bytes_by_section;

impl CoreHandle {
    /// Stages a strictly allowlisted attachment into junction-checked
    /// `tmp/open/<uuidv4>/<sanitized_name>` with **fail-closed** Windows Mark-of-the-Web
    /// (`:Zone.Identifier`) and returns the staged path for OS default-handler launch.
    ///
    /// Rejects non-allowlisted extensions with `CoreError::AttachmentOpenBlocked` before any
    /// network fetch or disk staging. Downloads `RemoteOnly` attachments on demand via the
    /// interactive priority IMAP slot into `blobs/<account_id>/<message_id>/<attachment_id>.bin`.
    pub async fn open_attachment(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
    ) -> Result<PathBuf, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "open_attachment",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let target = self
            .load_attachment_target(account_id, message_id, attachment_id, "open_attachment")
            .await?;

        let sanitized_name = sanitize_attachment_filename(&target.filename);
        if classify_attachment(&sanitized_name) != AttachmentSafety::SafeOpen {
            return Err(CoreError::AttachmentOpenBlocked);
        }

        let bytes = self.ensure_attachment_cached(&target).await?;

        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "open_attachment",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let paths = self.paths.clone();
        tokio::task::spawn_blocking(move || {
            paths.export_tmp_open_attachment(&sanitized_name, &bytes)
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "open_attachment_export",
            reason: "export_task_panicked",
        })?
    }

    /// Saves an attachment (any extension, including save-only types) to `destination` and writes
    /// Windows Mark-of-the-Web (`:Zone.Identifier`) **best-effort**.
    ///
    /// Downloads `RemoteOnly` attachments on demand via the interactive priority IMAP slot into
    /// `blobs/<account_id>/<message_id>/<attachment_id>.bin` before writing `destination`.
    pub async fn save_attachment(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
        destination: PathBuf,
    ) -> Result<(), CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "save_attachment",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let target = self
            .load_attachment_target(account_id, message_id, attachment_id, "save_attachment")
            .await?;

        let bytes = self.ensure_attachment_cached(&target).await?;

        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "save_attachment",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        tokio::task::spawn_blocking(move || {
            AppPaths::save_attachment_to_path(&destination, &bytes)
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "save_attachment_write",
            reason: "save_task_panicked",
        })?
    }

    async fn load_attachment_target(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        attachment_id: &AttachmentId,
        op: &'static str,
    ) -> Result<AttachmentFetchTarget, CoreError> {
        let aid = account_id.clone();
        let mid = message_id.clone();
        let att_id = attachment_id.clone();
        self.read_pool
            .read(op, move |conn| {
                crate::store::load_attachment_fetch_target_sync(conn, &aid, &mid, &att_id)
            })
            .await?
            .ok_or(CoreError::Validation("Attachment not found"))
    }

    async fn read_cached_attachment_blob(
        &self,
        target: &AttachmentFetchTarget,
    ) -> Result<Option<Vec<u8>>, CoreError> {
        if target.blob_state != AttachmentBlobState::Cached {
            return Ok(None);
        }
        let blob_uuid = target
            .blob_uuid
            .as_deref()
            .unwrap_or(target.attachment_id.as_str())
            .to_owned();
        let paths = self.paths.clone();
        let aid = target.account_id.clone();
        let mid = target.message_id.clone();
        tokio::task::spawn_blocking(move || paths.read_blob_verified(&aid, &mid, &blob_uuid))
            .await
            .map_err(|_| CoreError::Runtime {
                op: "read_attachment_blob",
                reason: "blob_task_panicked",
            })?
    }

    /// Returns verified local bytes for `target`, downloading on demand via the 1-permit
    /// interactive priority IMAP slot and persisting via Copy-Commit-Sweep when `RemoteOnly`.
    async fn ensure_attachment_cached(
        &self,
        target: &AttachmentFetchTarget,
    ) -> Result<Vec<u8>, CoreError> {
        if let Some(bytes) = self.read_cached_attachment_blob(target).await? {
            return Ok(bytes);
        }

        let _priority_permit = self
            .sync_supervisor
            .acquire_priority_slot(&target.account_id)
            .await?;

        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "fetch_attachment",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(&target.account_id)?;

        // Re-check after acquiring the priority slot in case a concurrent caller cached it.
        let target = self
            .load_attachment_target(
                &target.account_id,
                &target.message_id,
                &target.attachment_id,
                "fetch_attachment_recheck",
            )
            .await?;
        if let Some(bytes) = self.read_cached_attachment_blob(&target).await? {
            return Ok(bytes);
        }

        let (Some(remote_folder_name), Some(uid)) = (&target.remote_folder_name, target.uid) else {
            return Err(CoreError::AttachmentUnavailableOffline);
        };

        let account = {
            let aid = target.account_id.clone();
            self.read_pool
                .read("fetch_attachment_account", move |conn| {
                    crate::store::load_account_summary_sync(conn, &aid)
                })
                .await?
        }
        .ok_or(CoreError::Validation("Account not found"))?;

        let imap_password = {
            let _edit_guard = self.keyring_edit_lock.lock().await;
            let creds = Arc::clone(&self.credentials);
            let aid = target.account_id.clone();
            tokio::task::spawn_blocking(move || creds.get(&aid, CredentialSlot::ImapPass))
                .await
                .map_err(|_| CoreError::Runtime {
                    op: "fetch_attachment_keyring",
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
            | CoreError::Io { .. } => CoreError::AttachmentUnavailableOffline,
            other => other,
        };

        let mut session = self
            .imap
            .open_sync_session(&params)
            .await
            .map_err(map_offline)?;

        let selected = match session.select_mailbox(remote_folder_name).await {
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
            return Err(CoreError::AttachmentUnavailableOffline);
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
            return Err(CoreError::AttachmentUnavailableOffline);
        };

        let Some(bytes) = extract_attachment_bytes_by_section(
            &full.rfc822_bytes,
            &target.imap_section,
            &target.filename,
            &target.mime_type,
        ) else {
            return Err(CoreError::AttachmentUnavailableOffline);
        };

        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "fetch_attachment",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(&target.account_id)?;

        // Copy-Commit-Sweep: persist `blobs/<account_id>/<message_id>/<attachment_id>.bin`
        // BEFORE marking `blob_state = 'Cached'` in SQLite.
        let blob_uuid = target.attachment_id.as_str().to_owned();
        let written_path = {
            let paths = self.paths.clone();
            let aid = target.account_id.clone();
            let mid = target.message_id.clone();
            let uuid_for_write = blob_uuid.clone();
            let bytes_for_write = bytes.clone();
            tokio::task::spawn_blocking(move || {
                paths.write_blob_atomic(&aid, &mid, &uuid_for_write, &bytes_for_write)
            })
            .await
            .map_err(|_| CoreError::Runtime {
                op: "fetch_attachment_write_blob",
                reason: "blob_task_panicked",
            })??
        };

        let commit_res = if self.shut_down.load(Ordering::SeqCst) {
            Err(CoreError::Runtime {
                op: "fetch_attachment",
                reason: "core_shut_down",
            })
        } else if let Err(err) = self.ensure_not_fenced(&target.account_id) {
            Err(err)
        } else {
            let guard = self.store.lock().await;
            match guard.as_ref() {
                Some(store) => {
                    store
                        .mark_attachment_cached(
                            &target.account_id,
                            &target.message_id,
                            &target.attachment_id,
                            &blob_uuid,
                            bytes.len() as u64,
                        )
                        .await
                }
                None => Err(CoreError::Runtime {
                    op: "fetch_attachment",
                    reason: "core_shut_down",
                }),
            }
        };

        match commit_res {
            Ok(()) => {
                let _ = self
                    .refresh_tx
                    .send(RefreshSignal::MailboxUpdated(target.account_id.clone()));
                Ok(bytes)
            }
            Err(err) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = std::fs::remove_file(written_path);
                })
                .await;
                Err(err)
            }
        }
    }
}
