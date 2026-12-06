//! Attachment inspection rows, safe-open / save-only guards, `rfd 0.17.0` Save dialog,
//! and `open 5.4.5` default-handler launch for `MessageView`.

use std::path::PathBuf;
use std::sync::Arc;

use iced::widget::{column, container, row, text, tooltip};
use iced::{Alignment, Background, Border, Element, Fill, Padding, Task};
use mail_core::domain::{
    AccountId, AttachmentBlobState, AttachmentId, AttachmentSummary, MessageId, ThreadMessageDetail,
};
use mail_core::error::CoreError;
use mail_render::attachments::{
    AttachmentSafety, classify_attachment, format_attachment_size, sanitize_attachment_filename,
    save_only_label,
};

use crate::app::focus::{MessageViewFocus, SurfaceFocus};
use crate::app::widgets::{IconButtonStyle, tooltip_icon_button};
use crate::app::{ActiveSurface, AppState, Message, format_user_error};
use crate::theme::{icons, tokens};

/// Redacted error classification for on-demand attachment `open` / `save` calls.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentActionError {
    Offline,
    Other(String),
}

/// Per-attachment UI state inside `MessageViewState`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentActionState {
    Busy,
    Offline,
    Failed(String),
}

impl AppState {
    /// Downloads (if `RemoteOnly`) and opens a strictly allowlisted attachment via `CoreHandle::open_attachment`.
    pub(in crate::app) fn handle_open_attachment(
        &mut self,
        account_id: AccountId,
        message_id: MessageId,
        attachment_id: AttachmentId,
    ) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
            || matches!(
                self.message_view.attachment_states.get(&attachment_id),
                Some(AttachmentActionState::Busy)
            )
        {
            return Task::none();
        }

        // Defense-in-depth UI allowlist check (mirrored in `mail-core::CoreHandle::open_attachment`).
        let is_safe = self
            .message_view
            .detail
            .as_ref()
            .and_then(|d| d.messages.iter().find(|m| m.message_id == message_id))
            .and_then(|m| m.attachments.iter().find(|a| a.attachment_id == attachment_id))
            .is_some_and(|a| classify_attachment(&a.filename) == AttachmentSafety::SafeOpen);
        if !is_safe {
            return Task::none();
        }

        self.message_view
            .attachment_states
            .insert(attachment_id.clone(), AttachmentActionState::Busy);
        let seq = self.message_view.attachment_seq;
        let att_for_cb = attachment_id.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.open_attachment(&account_id, &message_id, &attachment_id)
                    .await
                    .map_err(map_attachment_error)
            },
            move |res| Message::AttachmentOpened(seq, att_for_cb, res),
        )
    }

    pub(in crate::app) fn handle_attachment_opened(
        &mut self,
        seq: u64,
        attachment_id: AttachmentId,
        result: Result<PathBuf, AttachmentActionError>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.attachment_seq
        {
            return Task::none();
        }

        match result {
            Ok(staged_path) => {
                self.message_view.attachment_states.remove(&attachment_id);
                self.mark_attachment_cached_in_view(&attachment_id);
                if !self.open_local_path(&staged_path) {
                    self.message_view.attachment_states.insert(
                        attachment_id,
                        AttachmentActionState::Failed(String::from(
                            "Could not open attachment with the default application.",
                        )),
                    );
                }
            }
            Err(AttachmentActionError::Offline) => {
                self.message_view
                    .attachment_states
                    .insert(attachment_id, AttachmentActionState::Offline);
            }
            Err(AttachmentActionError::Other(err)) => {
                self.message_view
                    .attachment_states
                    .insert(attachment_id, AttachmentActionState::Failed(err));
            }
        }
        Task::none()
    }

    /// Opens the native Windows `rfd 0.17.0` Save dialog prefilled with `sanitized_name`.
    pub(in crate::app) fn handle_save_attachment_requested(
        &mut self,
        account_id: AccountId,
        message_id: MessageId,
        attachment_id: AttachmentId,
        sanitized_name: String,
    ) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::MessageView
            || matches!(
                self.message_view.attachment_states.get(&attachment_id),
                Some(AttachmentActionState::Busy)
            )
        {
            return Task::none();
        }

        self.message_view
            .attachment_states
            .insert(attachment_id.clone(), AttachmentActionState::Busy);
        let safe_name = sanitize_attachment_filename(&sanitized_name);
        let seq = self.message_view.attachment_seq;
        Task::perform(
            async move {
                rfd::AsyncFileDialog::new()
                    .set_file_name(&safe_name)
                    .save_file()
                    .await
                    .map(|handle| handle.path().to_path_buf())
            },
            move |destination| Message::SaveAttachmentDestinationChosen {
                seq,
                account_id,
                message_id,
                attachment_id,
                destination,
            },
        )
    }

    /// Downloads (if `RemoteOnly`) and saves the attachment to the chosen destination path.
    pub(in crate::app) fn handle_save_attachment_destination_chosen(
        &mut self,
        seq: u64,
        account_id: AccountId,
        message_id: MessageId,
        attachment_id: AttachmentId,
        destination: Option<PathBuf>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.attachment_seq
        {
            return Task::none();
        }
        let Some(dest) = destination else {
            self.message_view.attachment_states.remove(&attachment_id);
            return Task::none();
        };

        self.message_view
            .attachment_states
            .insert(attachment_id.clone(), AttachmentActionState::Busy);
        let att_for_cb = attachment_id.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.save_attachment(&account_id, &message_id, &attachment_id, dest)
                    .await
                    .map_err(map_attachment_error)
            },
            move |res| Message::AttachmentSaved(seq, att_for_cb, res),
        )
    }

    pub(in crate::app) fn handle_attachment_saved(
        &mut self,
        seq: u64,
        attachment_id: AttachmentId,
        result: Result<(), AttachmentActionError>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.surface != ActiveSurface::MessageView
            || seq != self.message_view.attachment_seq
        {
            return Task::none();
        }

        match result {
            Ok(()) => {
                self.message_view.attachment_states.remove(&attachment_id);
                self.mark_attachment_cached_in_view(&attachment_id);
            }
            Err(AttachmentActionError::Offline) => {
                self.message_view
                    .attachment_states
                    .insert(attachment_id, AttachmentActionState::Offline);
            }
            Err(AttachmentActionError::Other(err)) => {
                self.message_view
                    .attachment_states
                    .insert(attachment_id, AttachmentActionState::Failed(err));
            }
        }
        Task::none()
    }

    fn mark_attachment_cached_in_view(&mut self, attachment_id: &AttachmentId) {
        if let Some(detail) = self.message_view.detail.as_mut() {
            for msg in &mut detail.messages {
                if let Some(att) = msg
                    .attachments
                    .iter_mut()
                    .find(|a| &a.attachment_id == attachment_id)
                {
                    att.blob_state = AttachmentBlobState::Cached;
                    break;
                }
            }
        }
    }

    /// Renders flat `{rounded.sm}` Attachment Rows for one message with zero section heading.
    pub(super) fn view_message_attachments<'a>(
        &'a self,
        msg: &'a ThreadMessageDetail,
        interactions_enabled: bool,
        button_size: f32,
    ) -> Element<'a, Message> {
        let mut rows_col = column![].spacing(tokens::SPACE_2).width(Fill);
        for att in &msg.attachments {
            rows_col = rows_col.push(self.view_attachment_row(
                msg,
                att,
                interactions_enabled,
                button_size,
            ));
        }
        container(rows_col)
            .max_width(tokens::CANVAS_PROSE_MAX_WIDTH)
            .width(Fill)
            .into()
    }

    fn view_attachment_row<'a>(
        &'a self,
        msg: &'a ThreadMessageDetail,
        att: &'a AttachmentSummary,
        interactions_enabled: bool,
        button_size: f32,
    ) -> Element<'a, Message> {
        let sanitized_name = sanitize_attachment_filename(&att.filename);
        let safety = classify_attachment(&sanitized_name);
        let size_label = format_attachment_size(att.size_bytes);
        let state = self.message_view.attachment_states.get(&att.attachment_id);
        let is_busy = matches!(state, Some(AttachmentActionState::Busy));
        let actions_enabled = interactions_enabled && !is_busy;

        let is_save_only = safety == AttachmentSafety::SaveOnly;
        let leading_icon = if is_save_only {
            icons::icon(icons::IconKind::Alert, icons::ICON_SIZE_SM, tokens::WARNING)
        } else {
            icons::icon(
                icons::IconKind::Attach,
                icons::ICON_SIZE_SM,
                tokens::INK_SECONDARY,
            )
        };

        let mut meta_row = row![
            text(sanitized_name.clone())
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::FONT_SANS_MEDIUM)
                .color(tokens::INK_PRIMARY),
            text(size_label)
                .size(tokens::BODY_SM.size)
                .line_height(tokens::BODY_SM.line_height)
                .font(tokens::BODY_SM.font)
                .color(tokens::INK_MUTED),
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center);

        if is_save_only {
            let guard_label = save_only_label(&sanitized_name);
            meta_row = meta_row.push(
                text(guard_label)
                    .size(tokens::LABEL_SM.size)
                    .line_height(tokens::LABEL_SM.line_height)
                    .font(tokens::FONT_SANS_SEMI_BOLD)
                    .color(tokens::WARNING),
            );
        }

        let save_focused = self.is_surface_focus(&SurfaceFocus::MessageView(
            MessageViewFocus::AttachmentSave(msg.message_id.clone(), att.attachment_id.clone()),
        ));
        let save_btn = tooltip_icon_button(
            icons::IconKind::Save,
            icons::ICON_SIZE_SM,
            button_size,
            "Save attachment",
            IconButtonStyle::Triage {
                active: is_save_only,
                focused: save_focused,
                warning_tint: is_save_only,
            },
            actions_enabled.then(|| Message::SaveAttachmentRequested {
                account_id: msg.account_id.clone(),
                message_id: msg.message_id.clone(),
                attachment_id: att.attachment_id.clone(),
                sanitized_name,
            }),
            tooltip::Position::Top,
        );

        let mut actions_row = row![save_btn]
            .spacing(tokens::SPACE_1)
            .align_y(Alignment::Center);

        // Strictly omit `Open` on non-allowlisted attachments (zero `Open anyway` bypass).
        if !is_save_only {
            let open_focused = self.is_surface_focus(&SurfaceFocus::MessageView(
                MessageViewFocus::AttachmentOpen(
                    msg.message_id.clone(),
                    att.attachment_id.clone(),
                ),
            ));
            let open_btn = tooltip_icon_button(
                icons::IconKind::Open,
                icons::ICON_SIZE_SM,
                button_size,
                "Open attachment",
                IconButtonStyle::Triage {
                    active: false,
                    focused: open_focused,
                    warning_tint: false,
                },
                actions_enabled.then(|| Message::OpenAttachment {
                    account_id: msg.account_id.clone(),
                    message_id: msg.message_id.clone(),
                    attachment_id: att.attachment_id.clone(),
                }),
                tooltip::Position::Top,
            );
            actions_row = actions_row.push(open_btn);
        }

        let top_row = row![
            leading_icon,
            container(meta_row).width(Fill),
            actions_row,
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        let mut body_col = column![top_row].spacing(tokens::SPACE_1).width(Fill);

        match state {
            Some(AttachmentActionState::Offline) => {
                body_col = body_col.push(
                    text("Offline · Reconnect to download")
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                );
            }
            Some(AttachmentActionState::Failed(err)) => {
                body_col = body_col.push(
                    text(err.as_str())
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::DANGER),
                );
            }
            Some(AttachmentActionState::Busy) | None => {}
        }

        let (bg_color, border_color) = if is_save_only {
            (tokens::WARNING_SOFT, tokens::WARNING)
        } else {
            (tokens::SURFACE_WELL, tokens::BORDER_HAIRLINE)
        };

        container(body_col)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_2,
            })
            .width(Fill)
            .style(move |_theme| container::Style {
                background: Some(Background::Color(bg_color)),
                border: Border {
                    color: border_color,
                    width: tokens::HAIRLINE_WIDTH,
                    radius: tokens::RADIUS_SM.into(),
                },
                ..container::Style::default()
            })
            .into()
    }
}

fn map_attachment_error(err: CoreError) -> AttachmentActionError {
    match err {
        CoreError::AttachmentUnavailableOffline => AttachmentActionError::Offline,
        other => AttachmentActionError::Other(format_user_error(&other)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_attachment_error_preserves_offline_and_formats_other_errors() {
        assert_eq!(
            map_attachment_error(CoreError::AttachmentUnavailableOffline),
            AttachmentActionError::Offline
        );
        assert!(matches!(
            map_attachment_error(CoreError::AttachmentOpenBlocked),
            AttachmentActionError::Other(msg) if !msg.is_empty()
        ));
    }
}
