use iced::Task;
use mail_core::domain::{DraftPrefill, StandardFolder, ThreadDetail, ThreadMessageDetail};

use crate::app::{ActiveSurface, AppState, Message};

/// Latest received message in the thread.
fn latest_reply_source(detail: &ThreadDetail) -> Option<&ThreadMessageDetail> {
    detail.messages.iter().rev().find(|msg| {
        !matches!(
            msg.standard_folder,
            StandardFolder::Sent | StandardFolder::Trash | StandardFolder::Junk
        )
    })
}

/// Whether a thread has at least one visible received message to reply to.
pub(crate) fn has_received_source(detail: &ThreadDetail) -> bool {
    detail.messages.iter().any(|msg| {
        !matches!(
            msg.standard_folder,
            StandardFolder::Sent | StandardFolder::Trash | StandardFolder::Junk
        )
    })
}

impl AppState {
    pub(in crate::app) fn handle_reply_from_message_view(
        &mut self,
        reply_all: bool,
    ) -> Task<Message> {
        if self.surface != ActiveSurface::MessageView
            || self.shutting_down
            || self.modal.is_some()
        {
            return Task::none();
        }
        let (Some(account_id), Some(thread_id)) = (
            self.message_view.account_id.clone(),
            self.message_view.thread_id.clone(),
        ) else {
            return Task::none();
        };
        let Some(detail) = self.message_view.detail.as_ref() else {
            self.error_banner = Some(String::from("No message to reply to"));
            return Task::none();
        };
        if !has_received_source(detail) {
            self.error_banner = Some(String::from("No message to reply to"));
            return Task::none();
        }
        let Some(source) = latest_reply_source(detail).map(|msg| msg.message_id.clone()) else {
            self.error_banner = Some(String::from("No message to reply to"));
            return Task::none();
        };
        let prefill = if reply_all {
            DraftPrefill::ReplyAll {
                thread_id,
                source_message_id: Some(source),
            }
        } else {
            DraftPrefill::Reply {
                thread_id,
                source_message_id: Some(source),
            }
        };
        self.open_composer(Some(account_id), prefill)
    }

    pub(in crate::app) fn handle_forward_from_message_view(&mut self) -> Task<Message> {
        if self.surface != ActiveSurface::MessageView
            || self.shutting_down
            || self.modal.is_some()
        {
            return Task::none();
        }
        let (Some(account_id), Some(thread_id)) = (
            self.message_view.account_id.clone(),
            self.message_view.thread_id.clone(),
        ) else {
            return Task::none();
        };
        let Some(source) = self
            .message_view
            .detail
            .as_ref()
            .and_then(|detail| detail.messages.last())
            .map(|msg| msg.message_id.clone())
        else {
            self.error_banner = Some(String::from("No message to forward"));
            return Task::none();
        };
        self.open_composer(
            Some(account_id),
            DraftPrefill::Forward {
                thread_id,
                source_message_id: Some(source),
            },
        )
    }
}
