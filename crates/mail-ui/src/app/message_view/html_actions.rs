//! HTML session prep, hyperlink validation, opt-in remote image loading, plain-text toggle,
//! and Browser Fallback export handlers for `ActiveSurface::MessageView`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use iced::Task;
use mail_core::domain::{AccountId, MessageId};
use mail_render::document::EmailDocumentSession;
use mail_render::links::{ValidatedLink, validate_hyperlink};

use super::html_view::{self, MessageHtmlState, PreparedHtmlSession};
use super::BROWSER_FALLBACK_NOTICE;
use crate::app::{ActiveSurface, AppState, Message, format_user_error};

/// Calm per-message notice shown when a `Load images` request returns zero validated images
/// (e.g. offline, blocked SSRF, or unavailable remote hosts), keeping `Load images` retryable.
pub const REMOTE_IMAGES_UNAVAILABLE_NOTICE: &str = "Images unavailable";

impl AppState {
    pub(super) fn spawn_prepare_html_task(
        &mut self,
        account_id: AccountId,
        message_id: MessageId,
        raw_html: String,
        raw_plain: Option<String>,
    ) -> Task<Message> {
        self.message_view
            .html_states
            .insert(message_id.clone(), MessageHtmlState::Preparing);
        let seq = self.message_view.html_seq;
        let msg_for_cb = message_id.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                let cid_blobs = core
                    .load_inline_cid_blobs(&account_id, &message_id)
                    .await
                    .unwrap_or_default();
                tokio::task::spawn_blocking(move || {
                    html_view::prepare_html_session_blocking(raw_html, raw_plain, cid_blobs)
                })
                .await
                .unwrap_or(Err("html_blocking_task_panicked"))
            },
            move |res| Message::HtmlSessionPrepared(seq, msg_for_cb, res),
        )
    }

    pub(in crate::app) fn handle_html_session_prepared(
        &mut self,
        seq: u64,
        message_id: MessageId,
        result: Result<EmailDocumentSession, &'static str>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.html_seq
        {
            return Task::none();
        }

        match result {
            Ok(session) => {
                self.message_view.html_states.insert(
                    message_id,
                    MessageHtmlState::Ready(Box::new(PreparedHtmlSession::new(session))),
                );
            }
            Err(_) => {
                let fallback = self
                    .message_view
                    .detail
                    .as_ref()
                    .and_then(|d| d.messages.iter().find(|m| m.message_id == message_id))
                    .map(|m| m.body_plain.clone())
                    .unwrap_or_default();
                self.message_view
                    .html_states
                    .insert(message_id, MessageHtmlState::DegradedPlain(fallback));
            }
        }
        Task::none()
    }

    /// Validates a clicked hyperlink via `mail_render::links::validate_hyperlink` (`url 2.5.7`):
    /// - `http`/`https` with non-empty host -> opens in system default browser via `open 5.4.5`.
    /// - `mailto:` -> records validated internal `OpenMailto` effect (`last_mailto_effect`).
    /// - All other schemes (`file:`, `javascript:`, `data:`, UNC, control chars) -> rejected silently.
    pub(in crate::app) fn handle_open_hyperlink(&mut self, raw_url: String) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        match validate_hyperlink(&raw_url) {
            Some(ValidatedLink::ExternalHttp(url)) => {
                self.open_external_url(&url);
            }
            Some(ValidatedLink::Mailto(target)) => {
                let account_id = self.message_view.account_id.clone();
                self.last_mailto_effect = Some(target.clone());
                if account_id.is_some() {
                    let prefill = mail_core::domain::DraftPrefill::Mailto {
                        to_addrs: target.to,
                        cc_addrs: target.cc,
                        bcc_addrs: target.bcc,
                        subject: target.subject.unwrap_or_default(),
                        body_text: target.body.unwrap_or_default(),
                    };
                    return self.open_composer(account_id, prefill);
                }
            }
            None => {}
        }
        Task::none()
    }

    /// Opts in to loading remote images for one message in ephemeral session state and triggers
    /// `CoreHandle::fetch_remote_images`.
    pub(in crate::app) fn handle_load_remote_images(
        &mut self,
        message_id: MessageId,
    ) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
            || self.message_view.allow_remote_images.contains(&message_id)
            || self.message_view.loading_remote_images.contains(&message_id)
        {
            return Task::none();
        }
        let urls = match self.message_view.html_states.get(&message_id) {
            Some(MessageHtmlState::Ready(prepared)) => {
                prepared.session.remote_image_urls().to_vec()
            }
            _ => return Task::none(),
        };
        if urls.is_empty() {
            return Task::none();
        }

        self.message_view.remote_image_notices.remove(&message_id);
        self.message_view
            .loading_remote_images
            .insert(message_id.clone());
        let seq = self.message_view.remote_images_seq;
        let msg_for_cb = message_id.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.fetch_remote_images(urls)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::RemoteImagesLoaded(seq, msg_for_cb, res),
        )
    }

    pub(in crate::app) fn handle_remote_images_loaded(
        &mut self,
        seq: u64,
        message_id: MessageId,
        result: Result<HashMap<String, Vec<u8>>, String>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.remote_images_seq
        {
            return Task::none();
        }
        self.message_view.loading_remote_images.remove(&message_id);

        match result {
            Ok(blobs) if blobs.is_empty() => {
                // Keep `allow_remote_images` unset so `[image-off] Load images` stays retryable
                // when offline or when every remote image failed validation.
                self.message_view
                    .remote_image_notices
                    .insert(message_id, REMOTE_IMAGES_UNAVAILABLE_NOTICE);
            }
            Ok(blobs) => {
                self.message_view.remote_image_notices.remove(&message_id);
                self.message_view
                    .allow_remote_images
                    .insert(message_id.clone());
                if let Some(MessageHtmlState::Ready(prepared)) =
                    self.message_view.html_states.get_mut(&message_id)
                {
                    prepared.set_remote_images(blobs);
                }
            }
            Err(err) => {
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    /// Toggles between sanitized HTML and local zero-network plain text without any network calls.
    pub(in crate::app) fn handle_toggle_plain_text_mode(&mut self) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
            || !self.message_view.has_html_messages()
        {
            return Task::none();
        }
        self.message_view.plain_text_mode = !self.message_view.plain_text_mode;
        Task::none()
    }

    /// Exports the latest HTML message in the viewed thread as a CSP-hardened snapshot in `tmp/`
    /// and opens it in the user's default browser in 1 click.
    pub(in crate::app) fn handle_open_in_browser(&mut self) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
        {
            return Task::none();
        }
        let Some((account_id, message_id, raw_html)) = self
            .message_view
            .detail
            .as_ref()
            .and_then(|detail| {
                detail.messages.iter().rev().find_map(|m| {
                    let html = m.raw_html.as_deref().filter(|h| !h.trim().is_empty())?;
                    Some((m.account_id.clone(), m.message_id.clone(), html.to_owned()))
                })
            })
        else {
            return Task::none();
        };

        self.message_view.browser_fallback_seq =
            self.message_view.browser_fallback_seq.wrapping_add(1);
        let seq = self.message_view.browser_fallback_seq;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.export_browser_fallback_html(&account_id, &message_id, raw_html)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::BrowserFallbackExported(seq, res),
        )
    }

    pub(in crate::app) fn handle_browser_fallback_exported(
        &mut self,
        seq: u64,
        result: Result<PathBuf, String>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.browser_fallback_seq
        {
            return Task::none();
        }
        match result {
            Ok(path) => {
                if self.open_local_path(&path) {
                    self.message_view.browser_fallback_notice =
                        Some(BROWSER_FALLBACK_NOTICE.to_owned());
                } else {
                    self.error_banner = Some(String::from("Unable to open browser."));
                }
            }
            Err(err) => {
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    pub(in crate::app) fn handle_dismiss_browser_fallback_notice(&mut self) -> Task<Message> {
        self.message_view.browser_fallback_notice = None;
        Task::none()
    }
}
