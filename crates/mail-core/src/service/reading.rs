//! Thread detail loading, local inline `cid:` blob reading, and on-demand priority body fetching.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use super::{CoreHandle, RefreshSignal};
use crate::credentials::CredentialSlot;
use crate::domain::{
    AccountId, FetchedBodyDetail, MessageBodyState, MessageId, StandardFolder, ThreadDetail,
    ThreadId,
};
use crate::error::CoreError;
use crate::net::{ConnectionParams, FetchedFullMessage};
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
                    Ok(Some(bytes))
                        if crate::net::remote_images::validate_cid_raster_image_bytes(&bytes)
                            .is_some() =>
                    {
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

    /// Fetches opt-in remote images via the SSRF- and pixel-bomb-hardened [`RemoteImageFetcher`],
    /// returning validated raster bytes (`PNG`/`JPEG`/`GIF`/`WebP`) keyed by exact pre-redirect URL.
    pub async fn fetch_remote_images(
        &self,
        urls: Vec<String>,
    ) -> Result<HashMap<String, Vec<u8>>, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "fetch_remote_images",
                reason: "core_shut_down",
            });
        }
        Ok(self.remote_image_fetcher.fetch_many(urls).await)
    }

    /// Builds a CSP-hardened, `<style>`-sanitized, raster-`cid:`-inlined Browser Fallback HTML5
    /// document and writes it to a UUIDv4 `create_new(true)` `.html` snapshot inside
    /// junction-checked `tmp/`.
    pub async fn export_browser_fallback_html(
        &self,
        account_id: &AccountId,
        message_id: &MessageId,
        raw_html: String,
    ) -> Result<PathBuf, CoreError> {
        if self.shut_down.load(Ordering::SeqCst) {
            return Err(CoreError::Runtime {
                op: "export_browser_fallback_html",
                reason: "core_shut_down",
            });
        }
        self.ensure_not_fenced(account_id)?;

        let cid_blobs = self
            .load_inline_cid_blobs(account_id, message_id)
            .await
            .unwrap_or_default();
        let paths = self.paths.clone();

        tokio::task::spawn_blocking(move || {
            let doc = mail_render::sanitize::build_browser_fallback_html(&raw_html, &cid_blobs)
                .map_err(|_| CoreError::Validation("Unable to prepare browser preview"))?;
            paths.write_tmp_html_snapshot(&doc)
        })
        .await
        .map_err(|_| CoreError::Runtime {
            op: "export_browser_fallback_html",
            reason: "export_task_panicked",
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
            let aid = account_id.clone();
            let mid = message_id.clone();
            let attachments = self
                .read_pool
                .read("fetch_body_attachments", move |conn| {
                    crate::store::load_non_inline_attachments_sync(conn, &aid, &mid)
                })
                .await?;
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
                attachments,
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
            let aid = account_id.clone();
            let mid = message_id.clone();
            let attachments = self
                .read_pool
                .read("fetch_body_attachments", move |conn| {
                    crate::store::load_non_inline_attachments_sync(conn, &aid, &mid)
                })
                .await?;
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
                attachments,
            });
        }

        let (Some(remote_folder_name), Some(uid)) = (target.remote_folder_name, target.uid) else {
            return Err(CoreError::BodyUnavailableOffline);
        };

        let (selected_uidvalidity, full) = self
            .fetch_remote_rfc822_on_priority_slot(
                account_id,
                &remote_folder_name,
                uid,
                target.uidvalidity,
                "fetch_body_account",
                "fetch_body_keyring",
                || CoreError::BodyUnavailableOffline,
            )
            .await?;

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
            uidvalidity: selected_uidvalidity,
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

    /// Executes an on-demand RFC 822 fetch on an already-acquired 1-permit interactive priority
    /// IMAP slot, preserving account lookup, serialized keyring access, UIDVALIDITY validation,
    /// clean logout, and caller-specific offline error mapping.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn fetch_remote_rfc822_on_priority_slot<F>(
        &self,
        account_id: &AccountId,
        remote_folder_name: &str,
        uid: u32,
        expected_uidvalidity: Option<u32>,
        account_op: &'static str,
        keyring_op: &'static str,
        offline_err: F,
    ) -> Result<(u32, FetchedFullMessage), CoreError>
    where
        F: Fn() -> CoreError,
    {
        let account = {
            let aid = account_id.clone();
            self.read_pool
                .read(account_op, move |conn| {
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
                    op: keyring_op,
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
            | CoreError::Io { .. } => offline_err(),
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

        if let Some(expected_uv) = expected_uidvalidity
            && selected.uidvalidity != expected_uv
        {
            let _ = session.logout().await;
            return Err(offline_err());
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
            return Err(offline_err());
        };

        Ok((selected.uidvalidity, full))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::credentials::InMemoryCredentialStore;
    use crate::domain::{AccountId, MessageId};
    use crate::error::CoreError;
    use crate::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
    use crate::service::CoreHandle;
    use crate::storage_paths::AppPaths;

    struct NoopImap;
    impl ImapBackend for NoopImap {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct NoopSmtp;
    impl SmtpBackend for NoopSmtp {
        fn verify_connection<'a>(
            &'a self,
            _params: &'a ConnectionParams,
        ) -> BoxFuture<'a, Result<(), CoreError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn export_browser_fallback_html_inlines_local_cid_png_and_rejects_fenced_account() {
        let root = std::env::temp_dir().join(format!(
            "m41l-export-fallback-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            Arc::new(InMemoryCredentialStore::default()),
            Arc::new(NoopImap),
            Arc::new(NoopSmtp),
        )
        .await
        .expect("boot core");

        let acct_id = AccountId::new_v7();
        let msg_id = MessageId::new_v7();
        let blob_uuid = uuid::Uuid::new_v4().to_string();
        let png = valid_1x1_png();

        paths
            .write_blob_atomic(&acct_id, &msg_id, &blob_uuid, &png)
            .expect("write png blob");

        {
            let guard = core.store.lock().await;
            let store = guard.as_ref().expect("store open");
            let aid = acct_id.as_str().to_owned();
            let mid = msg_id.as_str().to_owned();
            let tid = crate::domain::ThreadId::new_v7().as_str().to_owned();
            let buid = blob_uuid.clone();
            store
                .write_immediate("seed_cid_for_export", move |tx| {
                    tx.execute(
                        "INSERT INTO accounts (
                            account_id, display_name, provider_kind,
                            imap_host, imap_port, imap_tls_mode, imap_username,
                            smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                            auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                            created_at, created_at_ms, updated_at, updated_at_ms
                         ) VALUES (?1, 'Test', 'custom', 'imap.test', 993, 'implicit_tls', 'u',
                                   'smtp.test', 587, 'required_starttls', 'u', 0, 'sender_identity',
                                   '5m', 1, '2026-12-05T00:00:00Z', 1000, '2026-12-05T00:00:00Z', 1000)",
                        rusqlite::params![aid],
                    )?;
                    tx.execute(
                        "INSERT INTO threads (
                            thread_id, account_id, subject, snippet, latest_message_at,
                            latest_message_at_ms, is_unread, is_starred, message_count,
                            created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, 'Subj', 'Snip', '2026-12-05T00:00:00Z',
                                   1000, 0, 0, 1, 1000, 1000)",
                        rusqlite::params![tid, aid],
                    )?;
                    tx.execute(
                        "INSERT INTO messages (
                            message_id, account_id, thread_id, standard_folder,
                            from_name, from_address, to_json, cc_json,
                            subject, snippet, received_at, received_at_ms,
                            size_bytes, is_unread, is_starred, has_attachments,
                            body_state, created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, ?3, 'inbox',
                                   'Alice', 'a@test', '[]', '[]',
                                   'Subj', 'Snip', '2026-12-05T00:00:00Z', 1000,
                                   512, 0, 0, 1, 'Cached', 1000, 1000)",
                        rusqlite::params![mid, aid, tid],
                    )?;
                    tx.execute(
                        "INSERT INTO attachments (
                            attachment_id, account_id, message_id, content_id, filename,
                            mime_type, size_bytes, is_inline, blob_uuid, blob_state
                         ) VALUES ('att-1', ?1, ?2, '<Logo@Test>', 'logo.png',
                                   'image/png', 12, 1, ?3, 'Cached')",
                        rusqlite::params![aid, mid, buid],
                    )?;
                    Ok(())
                })
                .await
                .expect("seed cid attachment");
        }

        let exported = core
            .export_browser_fallback_html(
                &acct_id,
                &msg_id,
                String::from("<p>Hi</p><img src=\"cid:<Logo@Test>\" alt=\"Logo\">"),
            )
            .await
            .expect("export succeeds");

        let html = std::fs::read_to_string(&exported).expect("read exported html");
        assert!(
            html.contains("src=\"data:image/png;base64,iVBORw0KGgo"),
            "expected inlined PNG cid data URI in exported snapshot:\n{html}"
        );

        // Fence account and verify export is rejected.
        core.fenced_accounts
            .lock()
            .unwrap()
            .insert(acct_id.clone());
        let fenced_err = core
            .export_browser_fallback_html(&acct_id, &msg_id, String::from("<p>Blocked</p>"))
            .await
            .expect_err("fenced account must be rejected");
        assert!(matches!(
            fenced_err,
            CoreError::Validation("Account removal in progress")
        ));

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn fetch_remote_images_delegates_and_rejects_after_shutdown() {
        let root = std::env::temp_dir().join(format!(
            "m41l-fetch-remote-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let core = CoreHandle::boot_with_ports(
            paths,
            Arc::new(InMemoryCredentialStore::default()),
            Arc::new(NoopImap),
            Arc::new(NoopSmtp),
        )
        .await
        .expect("boot core");

        // While running, delegates to production RemoteImageFetcher (blocks loopback SSRF cleanly).
        let fetched = core
            .fetch_remote_images(vec![String::from("http://127.0.0.1/blocked.png")])
            .await
            .expect("fetch_remote_images succeeds with blocked URL omitted");
        assert!(fetched.is_empty());

        core.shutdown().await.expect("shutdown");

        // After shutdown, returns CoreError::Runtime { op: "fetch_remote_images", reason: "core_shut_down" }.
        let err = core
            .fetch_remote_images(vec![String::from("https://cdn.example/a.png")])
            .await
            .expect_err("fetch_remote_images must fail after shutdown");
        assert!(matches!(
            err,
            CoreError::Runtime {
                op: "fetch_remote_images",
                reason: "core_shut_down",
            }
        ));

        let _ = std::fs::remove_dir_all(root);
    }

    fn valid_1x1_png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(1, 1, image::Rgba([0, 128, 255, 255]));
        let mut buf = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut buf, image::ImageFormat::Png)
            .expect("encode 1x1 png");
        buf.into_inner()
    }

    fn crafted_png_bomb(width: u32, height: u32) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc: u32 = 0xFFFF_FFFF;
            for &b in data {
                crc ^= u32::from(b);
                for _ in 0..8 {
                    crc = if (crc & 1) != 0 {
                        (crc >> 1) ^ 0xEDB8_8320
                    } else {
                        crc >> 1
                    };
                }
            }
            !crc
        }
        fn push_chunk(out: &mut Vec<u8>, type_and_data: &[u8]) {
            let len = (type_and_data.len() - 4) as u32;
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(type_and_data);
            out.extend_from_slice(&crc32(type_and_data).to_be_bytes());
        }
        let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        let mut ihdr = Vec::with_capacity(17);
        ihdr.extend_from_slice(b"IHDR");
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        push_chunk(&mut out, &ihdr);
        push_chunk(&mut out, b"IDAT");
        push_chunk(&mut out, b"IEND");
        out
    }

    #[tokio::test]
    async fn load_inline_cid_blobs_rejects_pixel_bomb_and_loads_valid_png() {
        let root = std::env::temp_dir().join(format!(
            "m41l-cid-pixel-bomb-{}",
            uuid::Uuid::new_v4()
        ));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let core = CoreHandle::boot_with_ports(
            paths.clone(),
            Arc::new(InMemoryCredentialStore::default()),
            Arc::new(NoopImap),
            Arc::new(NoopSmtp),
        )
        .await
        .expect("boot core");

        let acct_id = AccountId::new_v7();
        let msg_id = MessageId::new_v7();
        let valid_uuid = uuid::Uuid::new_v4().to_string();
        let bomb_uuid = uuid::Uuid::new_v4().to_string();
        let valid_png = valid_1x1_png();
        let bomb_png = crafted_png_bomb(9000, 9000);

        paths
            .write_blob_atomic(&acct_id, &msg_id, &valid_uuid, &valid_png)
            .expect("write valid png");
        paths
            .write_blob_atomic(&acct_id, &msg_id, &bomb_uuid, &bomb_png)
            .expect("write bomb png");

        {
            let guard = core.store.lock().await;
            let store = guard.as_ref().expect("store open");
            let aid = acct_id.as_str().to_owned();
            let mid = msg_id.as_str().to_owned();
            let tid = crate::domain::ThreadId::new_v7().as_str().to_owned();
            let v_uuid = valid_uuid.clone();
            let b_uuid = bomb_uuid.clone();
            let v_len = valid_png.len() as i64;
            let b_len = bomb_png.len() as i64;
            store
                .write_immediate("seed_cid_pixel_bomb", move |tx| {
                    tx.execute(
                        "INSERT INTO accounts (
                            account_id, display_name, provider_kind,
                            imap_host, imap_port, imap_tls_mode, imap_username,
                            smtp_host, smtp_port, smtp_tls_mode, smtp_username,
                            auto_saves_sent, envelope_from_mode, sync_interval, notifications_enabled,
                            created_at, created_at_ms, updated_at, updated_at_ms
                         ) VALUES (?1, 'Test', 'custom', 'imap.test', 993, 'implicit_tls', 'u',
                                   'smtp.test', 587, 'required_starttls', 'u', 0, 'sender_identity',
                                   '5m', 1, '2026-12-05T00:00:00Z', 1000, '2026-12-05T00:00:00Z', 1000)",
                        rusqlite::params![aid],
                    )?;
                    tx.execute(
                        "INSERT INTO threads (
                            thread_id, account_id, subject, snippet, latest_message_at,
                            latest_message_at_ms, is_unread, is_starred, message_count,
                            created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, 'Subj', 'Snip', '2026-12-05T00:00:00Z',
                                   1000, 0, 0, 1, 1000, 1000)",
                        rusqlite::params![tid, aid],
                    )?;
                    tx.execute(
                        "INSERT INTO messages (
                            message_id, account_id, thread_id, standard_folder,
                            from_name, from_address, to_json, cc_json,
                            subject, snippet, received_at, received_at_ms,
                            size_bytes, is_unread, is_starred, has_attachments,
                            body_state, created_at_ms, updated_at_ms
                         ) VALUES (?1, ?2, ?3, 'inbox',
                                   'Alice', 'a@test', '[]', '[]',
                                   'Subj', 'Snip', '2026-12-05T00:00:00Z', 1000,
                                   512, 0, 0, 0, 'Cached', 1000, 1000)",
                        rusqlite::params![mid, aid, tid],
                    )?;
                    tx.execute(
                        "INSERT INTO attachments (
                            attachment_id, account_id, message_id, content_id, filename,
                            mime_type, size_bytes, is_inline, blob_uuid, blob_state
                         ) VALUES ('att-valid', ?1, ?2, '<ok@test>', 'ok.png',
                                   'image/png', ?3, 1, ?4, 'Cached')",
                        rusqlite::params![aid, mid, v_len, v_uuid],
                    )?;
                    tx.execute(
                        "INSERT INTO attachments (
                            attachment_id, account_id, message_id, content_id, filename,
                            mime_type, size_bytes, is_inline, blob_uuid, blob_state
                         ) VALUES ('att-bomb', ?1, ?2, '<bomb@test>', 'bomb.png',
                                   'image/png', ?3, 1, ?4, 'Cached')",
                        rusqlite::params![aid, mid, b_len, b_uuid],
                    )?;
                    Ok(())
                })
                .await
                .expect("seed cid blobs");
        }

        let loaded = core
            .load_inline_cid_blobs(&acct_id, &msg_id)
            .await
            .expect("load_inline_cid_blobs succeeds");
        assert_eq!(loaded.get("ok@test"), Some(&valid_png));
        assert!(
            !loaded.contains_key("bomb@test"),
            "9000x9000 PNG pixel-bomb cid blob must be rejected before decode"
        );

        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(root);
    }
}
