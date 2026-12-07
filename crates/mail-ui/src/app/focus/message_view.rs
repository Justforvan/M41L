//! Message View stop builder.

use mail_core::domain::StandardFolder;
use mail_render::attachments::{
    AttachmentSafety, classify_attachment, sanitize_attachment_filename,
};

use super::{FocusStop, MessageViewFocus, SurfaceFocus, stop};
use crate::app::mailbox_list::{RowTriageControl, triage_controls_for_folder};
use crate::app::message_view::{
    AttachmentActionState, MessageHtmlState, has_received_source, header_triage_action,
};
use crate::app::{ActiveSurface, AppState, Message};

impl AppState {
    pub(super) fn message_view_focus_stops(&self) -> Vec<FocusStop> {
        if self.surface != ActiveSurface::MessageView || self.shutting_down {
            return Vec::new();
        }
        let mut stops = vec![stop(
            SurfaceFocus::MessageView(MessageViewFocus::Back),
            Message::BackFromMessageView,
        )];
        let Some(detail) = self.message_view.detail.as_ref() else {
            return stops;
        };
        if detail.messages.is_empty() {
            return stops;
        }
        let has_reply_source = has_received_source(detail);
        if has_reply_source {
            stops.push(stop(
                SurfaceFocus::MessageView(MessageViewFocus::Reply),
                Message::ReplyFromMessageView,
            ));
            stops.push(stop(
                SurfaceFocus::MessageView(MessageViewFocus::ReplyAll),
                Message::ReplyAllFromMessageView,
            ));
        }
        stops.push(stop(
            SurfaceFocus::MessageView(MessageViewFocus::Forward),
            Message::ForwardFromMessageView,
        ));
        let is_unread = detail.is_unread;
        let is_starred = detail.is_starred;
        for &control in triage_controls_for_folder(self.message_view.folder) {
            stops.push(stop(
                SurfaceFocus::MessageView(MessageViewFocus::Triage(control)),
                header_triage_message(control, self.message_view.folder, is_unread, is_starred),
            ));
        }
        if self.message_view.has_html_messages() {
            stops.push(stop(
                SurfaceFocus::MessageView(MessageViewFocus::PlainText),
                Message::TogglePlainTextMode,
            ));
            stops.push(stop(
                SurfaceFocus::MessageView(MessageViewFocus::OpenBrowser),
                Message::OpenInBrowser,
            ));
        }

        for msg in &detail.messages {
            let blocked_remote = self
                .message_view
                .html_states
                .get(&msg.message_id)
                .is_some_and(|state| match state {
                    MessageHtmlState::Ready(prepared) => {
                        !prepared.session.remote_image_urls().is_empty()
                            && !self
                                .message_view
                                .allow_remote_images
                                .contains(&msg.message_id)
                            && !self
                                .message_view
                                .loading_remote_images
                                .contains(&msg.message_id)
                    }
                    _ => false,
                });
            if blocked_remote && !self.message_view.plain_text_mode {
                stops.push(stop(
                    SurfaceFocus::MessageView(MessageViewFocus::LoadImages(msg.message_id.clone())),
                    Message::LoadRemoteImages(msg.message_id.clone()),
                ));
            }
            for attachment in &msg.attachments {
                if matches!(
                    self.message_view
                        .attachment_states
                        .get(&attachment.attachment_id),
                    Some(AttachmentActionState::Busy)
                ) {
                    continue;
                }
                let sanitized_name = sanitize_attachment_filename(&attachment.filename);
                let is_safe = classify_attachment(&sanitized_name) == AttachmentSafety::SafeOpen;
                stops.push(stop(
                    SurfaceFocus::MessageView(MessageViewFocus::AttachmentSave(
                        msg.message_id.clone(),
                        attachment.attachment_id.clone(),
                    )),
                    Message::SaveAttachmentRequested {
                        account_id: msg.account_id.clone(),
                        message_id: msg.message_id.clone(),
                        attachment_id: attachment.attachment_id.clone(),
                        sanitized_name,
                    },
                ));
                if is_safe {
                    stops.push(stop(
                        SurfaceFocus::MessageView(MessageViewFocus::AttachmentOpen(
                            msg.message_id.clone(),
                            attachment.attachment_id.clone(),
                        )),
                        Message::OpenAttachment {
                            account_id: msg.account_id.clone(),
                            message_id: msg.message_id.clone(),
                            attachment_id: attachment.attachment_id.clone(),
                        },
                    ));
                }
            }
        }

        // Enter on the dock stop hands Tab/Enter ownership to the Quick Reply mapper.
        if self.message_view.quick_reply.draft.is_some()
            && !self.message_view.quick_reply.preparing
            && !self.message_view.quick_reply.sending
        {
            stops.push(stop(
                SurfaceFocus::MessageView(MessageViewFocus::QuickReply),
                Message::QuickReplyFocusMove(0),
            ));
        }
        stops
    }
}

fn header_triage_message(
    control: RowTriageControl,
    folder: StandardFolder,
    is_unread: bool,
    is_starred: bool,
) -> Message {
    Message::ReadingViewTriageRequested(header_triage_action(
        control, folder, is_unread, is_starred,
    ))
}
