//! Single-level confirmation modal state, keyboard focus trap, scrim overlay, and removal flow.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard;
use iced::mouse;
use iced::widget::{button, center, column, container, mouse_area, opaque, row, space, text};
use iced::{Alignment, Background, Border, Element, Fill, Padding, Task, window};
use mail_core::domain::{
    AccountId, AccountRemovalInspection, OutboxId, StandardFolder, ThreadId, ThreadTriageAction,
    TriageOutcome,
};

use super::mailbox_list::RowTriageControl;
use super::preferences::AccountRowStatus;
use super::widgets::{
    danger_pill_style, inline_status_strip, modal_cancel_button_style,
    modal_primary_pill_style,
};
use super::{ActiveSurface, AppState, Message, format_user_error};
use crate::theme::{icons, tokens};

/// Focused action inside an active `ConfirmationModal` (`Cancel` is always the safe default).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ModalFocus {
    #[default]
    Cancel,
    Confirm,
}

impl ModalFocus {
    /// Cycles keyboard focus strictly between `Cancel` and the confirmation button.
    pub const fn toggle(self) -> Self {
        match self {
            Self::Cancel => Self::Confirm,
            Self::Confirm => Self::Cancel,
        }
    }
}

/// Visual tone for a confirmation modal's primary action button.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmationTone {
    Danger,
    Primary,
}

/// Underlying trigger that receives a restored `2px` focus ring when a modal or popover dismisses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusTarget {
    RemoveAccountButton(AccountId),
    FolderTrigger,
    AccountTrigger,
    ThreadDeleteButton(ThreadId),
    OutboxRetryButton(OutboxId),
}

/// Typed action guarded by the single-level `ConfirmationModal`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfirmationAction {
    RemoveAccount {
        account_id: AccountId,
        display_name: String,
        unsent_drafts_count: u64,
        pending_outbox_count: u64,
    },
    ExpungeFromTrash {
        account_id: AccountId,
        thread_id: ThreadId,
        subject: String,
    },
    RetryUncertainOutbox {
        outbox_id: OutboxId,
    },
}

/// Reusable single-level confirmation dialog state (`UX-DR18`, max stack depth `1` via `Option`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmationModal {
    pub action: ConfirmationAction,
    pub return_focus: FocusTarget,
    pub focused: ModalFocus,
    pub busy: bool,
    pub error: Option<String>,
}

impl ConfirmationModal {
    /// Creates a guarded account-removal modal focused safely on `Cancel`.
    pub fn for_remove_account(inspection: AccountRemovalInspection) -> Self {
        let return_focus = FocusTarget::RemoveAccountButton(inspection.account_id.clone());
        Self {
            action: ConfirmationAction::RemoveAccount {
                account_id: inspection.account_id,
                display_name: inspection.display_name,
                unsent_drafts_count: inspection.unsent_drafts_count,
                pending_outbox_count: inspection.pending_outbox_count,
            },
            return_focus,
            focused: ModalFocus::Cancel,
            busy: false,
            error: None,
        }
    }

    /// Creates a guarded permanent-delete modal for a `Trash` thread focused safely on `Cancel`.
    pub fn for_expunge_from_trash(
        account_id: AccountId,
        thread_id: ThreadId,
        subject: String,
    ) -> Self {
        let return_focus = FocusTarget::ThreadDeleteButton(thread_id.clone());
        Self {
            action: ConfirmationAction::ExpungeFromTrash {
                account_id,
                thread_id,
                subject,
            },
            return_focus,
            focused: ModalFocus::Cancel,
            busy: false,
            error: None,
        }
    }

    /// Creates the single-level duplicate-risk guard for retrying an `Uncertain` item.
    pub fn for_retry_uncertain_outbox(outbox_id: OutboxId) -> Self {
        let return_focus = FocusTarget::OutboxRetryButton(outbox_id.clone());
        Self {
            action: ConfirmationAction::RetryUncertainOutbox { outbox_id },
            return_focus,
            focused: ModalFocus::Cancel,
            busy: false,
            error: None,
        }
    }

    pub fn title(&self) -> String {
        match &self.action {
            ConfirmationAction::RemoveAccount { display_name, .. } => {
                let name = display_name.trim();
                if name.is_empty() {
                    String::from("Remove account?")
                } else {
                    format!("Remove {name}?")
                }
            }
            ConfirmationAction::ExpungeFromTrash { .. } => String::from("Delete permanently?"),
            ConfirmationAction::RetryUncertainOutbox { .. } => String::from("Retry?"),
        }
    }

    /// Single terse Rule 4 safety sentence stating exact unsent draft/outbox counts when `> 0`.
    pub fn body(&self) -> String {
        match &self.action {
            ConfirmationAction::RemoveAccount {
                unsent_drafts_count,
                pending_outbox_count,
                ..
            } => format_remove_account_body(*unsent_drafts_count, *pending_outbox_count),
            ConfirmationAction::ExpungeFromTrash { .. } => String::from(
                "Permanently deletes Trash messages in this thread and cannot be undone.",
            ),
            ConfirmationAction::RetryUncertainOutbox { .. } => String::from(
                "This message may already have been delivered. Retrying can send a duplicate.",
            ),
        }
    }

    pub fn cancel_label(&self) -> &'static str {
        "Cancel"
    }

    pub fn confirm_label(&self) -> &'static str {
        match &self.action {
            ConfirmationAction::RemoveAccount { .. } => "Remove",
            ConfirmationAction::ExpungeFromTrash { .. } => "Delete",
            ConfirmationAction::RetryUncertainOutbox { .. } => "Retry",
        }
    }

    pub fn tone(&self) -> ConfirmationTone {
        match &self.action {
            ConfirmationAction::RemoveAccount { .. }
            | ConfirmationAction::ExpungeFromTrash { .. } => ConfirmationTone::Danger,
            ConfirmationAction::RetryUncertainOutbox { .. } => ConfirmationTone::Primary,
        }
    }

    pub fn targets_account(&self, account_id: &AccountId) -> bool {
        match &self.action {
            ConfirmationAction::RemoveAccount { account_id: id, .. }
            | ConfirmationAction::ExpungeFromTrash { account_id: id, .. } => id == account_id,
            ConfirmationAction::RetryUncertainOutbox { .. } => false,
        }
    }

    pub fn targets_outbox(&self, outbox_id: &OutboxId) -> bool {
        matches!(
            &self.action,
            ConfirmationAction::RetryUncertainOutbox { outbox_id: id } if id == outbox_id
        )
    }

    pub fn targets_thread(&self, thread_id: &ThreadId) -> bool {
        matches!(
            &self.action,
            ConfirmationAction::ExpungeFromTrash { thread_id: id, .. } if id == thread_id
        )
    }
}

/// Formats one terse Rule 4 safety sentence with exact singular/plural unsent counts and zero em dashes.
pub(crate) fn format_remove_account_body(
    unsent_drafts_count: u64,
    pending_outbox_count: u64,
) -> String {
    let draft_word = if unsent_drafts_count == 1 {
        "unsent draft"
    } else {
        "unsent drafts"
    };
    let outbox_word = if pending_outbox_count == 1 {
        "pending outbox message"
    } else {
        "pending outbox messages"
    };

    match (unsent_drafts_count, pending_outbox_count) {
        (0, 0) => String::from("Removes local cache and saved credentials from this device."),
        (d, 0) => format!(
            "Removes local cache, saved credentials, and {d} {draft_word} from this device."
        ),
        (0, o) => format!(
            "Removes local cache, saved credentials, and {o} {outbox_word} from this device."
        ),
        (d, o) => format!(
            "Removes local cache, saved credentials, {d} {draft_word}, and {o} {outbox_word} from this device."
        ),
    }
}

impl AppState {
    pub(super) fn handle_request_remove_account(&mut self, account_id: AccountId) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.inspecting_removal.is_some()
            || !self
                .snapshot
                .accounts
                .iter()
                .any(|acct| acct.account_id == account_id)
        {
            return Task::none();
        }
        self.restored_focus = None;
        self.removal_inspect_seq = self.removal_inspect_seq.wrapping_add(1);
        let seq = self.removal_inspect_seq;
        self.inspecting_removal = Some((account_id.clone(), seq));
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.inspect_account_removal(&acct_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::AccountRemovalInspected(account_id, seq, res),
        )
    }

    pub(super) fn handle_account_removal_inspected(
        &mut self,
        account_id: AccountId,
        seq: u64,
        result: Result<AccountRemovalInspection, String>,
    ) -> Task<Message> {
        if self.inspecting_removal.as_ref() != Some(&(account_id.clone(), seq)) {
            return Task::none();
        }
        self.inspecting_removal = None;
        if self.shutting_down
            || self.modal.is_some()
            || self.surface != ActiveSurface::Preferences
            || !self
                .snapshot
                .accounts
                .iter()
                .any(|acct| acct.account_id == account_id)
        {
            return Task::none();
        }
        match result {
            Ok(inspection) => {
                self.modal = Some(ConfirmationModal::for_remove_account(inspection));
            }
            Err(err_msg) => {
                self.account_statuses
                    .insert(account_id, AccountRowStatus::Error(err_msg));
            }
        }
        Task::none()
    }

    pub(super) fn handle_modal_dismissed(&mut self) -> Task<Message> {
        let Some(modal) = &self.modal else {
            return Task::none();
        };
        if modal.busy {
            return Task::none();
        }
        let return_focus = modal.return_focus.clone();
        self.modal = None;
        if let FocusTarget::ThreadDeleteButton(thread_id) = &return_focus {
            if self.surface == ActiveSurface::MessageView {
                self.restored_focus = None;
            } else if self.mailbox.folder == StandardFolder::Trash
                && self
                    .mailbox
                    .page
                    .rows
                    .iter()
                    .any(|r| &r.thread_id == thread_id)
            {
                self.mailbox.focused_thread_row = Some(thread_id.clone());
                self.mailbox.focused_triage_control = Some(RowTriageControl::Delete);
                self.restored_focus = Some(return_focus);
            } else {
                self.mailbox.reconcile_row_interactions();
                self.restored_focus = None;
            }
        } else {
            self.restored_focus = Some(return_focus);
        }
        Task::none()
    }

    pub(super) fn handle_modal_activate_focused(&mut self) -> Task<Message> {
        let Some(modal) = &self.modal else {
            return Task::none();
        };
        if modal.busy {
            return Task::none();
        }
        match modal.focused {
            ModalFocus::Cancel => self.handle_modal_dismissed(),
            ModalFocus::Confirm => self.handle_modal_confirmed(),
        }
    }

    pub(super) fn handle_modal_confirmed(&mut self) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        let Some(modal) = self.modal.as_mut() else {
            return Task::none();
        };
        if modal.busy {
            return Task::none();
        }
        modal.busy = true;
        modal.error = None;
        match &modal.action {
            ConfirmationAction::RemoveAccount { account_id, .. } => {
                let acct_id = account_id.clone();
                let acct_for_task = acct_id.clone();
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        core.confirm_remove_account(&acct_for_task)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::RemoveAccountCompleted(acct_id, res),
                )
            }
            ConfirmationAction::RetryUncertainOutbox { outbox_id } => {
                let id = outbox_id.clone();
                let id_for_msg = id.clone();
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        core.retry_outbox_item(&id)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::RetryOutboxCompleted(id_for_msg, res),
                )
            }
            ConfirmationAction::ExpungeFromTrash {
                account_id,
                thread_id,
                ..
            } => {
                let acct_id = account_id.clone();
                let tid = thread_id.clone();
                let tid_for_msg = tid.clone();
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        core.triage_thread(
                            &acct_id,
                            &tid,
                            StandardFolder::Trash,
                            ThreadTriageAction::ExpungeFromTrash,
                        )
                        .await
                        .map_err(|err| format_user_error(&err))
                    },
                    move |res| Message::ExpungeFromTrashCompleted(tid_for_msg, res),
                )
            }
        }
    }

    pub(super) fn handle_expunge_from_trash_completed(
        &mut self,
        thread_id: ThreadId,
        result: Result<TriageOutcome, String>,
    ) -> Task<Message> {
        match result {
            Ok(_) => {
                if self
                    .modal
                    .as_ref()
                    .is_some_and(|m| m.targets_thread(&thread_id))
                {
                    self.modal = None;
                }
                if self.mailbox.hovered_thread.as_ref() == Some(&thread_id) {
                    self.mailbox.hovered_thread = None;
                }
                if self.mailbox.focused_thread_row.as_ref() == Some(&thread_id) {
                    self.mailbox.focused_thread_row = None;
                    self.mailbox.focused_triage_control = None;
                }
                if matches!(
                    &self.restored_focus,
                    Some(FocusTarget::ThreadDeleteButton(id)) if id == &thread_id
                ) {
                    self.restored_focus = None;
                }
                if self.shutting_down {
                    return Task::none();
                }
                if self.surface == ActiveSurface::MessageView
                    && self.message_view.thread_id.as_ref() == Some(&thread_id)
                {
                    return self.exit_message_view_to_mailbox();
                }
                self.reload_mailbox_data_task()
            }
            Err(err_msg) => {
                if let Some(modal) = self.modal.as_mut()
                    && modal.targets_thread(&thread_id)
                {
                    modal.busy = false;
                    if !self.shutting_down {
                        modal.error = Some(err_msg);
                    }
                }
                Task::none()
            }
        }
    }

    pub(super) fn handle_remove_account_completed(
        &mut self,
        account_id: AccountId,
        result: Result<(), String>,
    ) -> Task<Message> {
        match result {
            Ok(()) => {
                if self.shutting_down {
                    if let Some(modal) = self.modal.as_mut()
                        && modal.targets_account(&account_id)
                    {
                        modal.busy = false;
                    }
                    return Task::none();
                }
                self.apply_account_removed(&account_id);
                self.reload_snapshot_task()
            }
            Err(err_msg) => {
                if let Some(modal) = self.modal.as_mut()
                    && modal.targets_account(&account_id)
                {
                    modal.busy = false;
                    if !self.shutting_down {
                        modal.error = Some(err_msg);
                    }
                }
                Task::none()
            }
        }
    }

    pub(super) fn handle_activate_restored_focus(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        match self.restored_focus.clone() {
            Some(FocusTarget::RemoveAccountButton(account_id))
                if self.surface == ActiveSurface::Preferences =>
            {
                self.handle_request_remove_account(account_id)
            }
            Some(FocusTarget::FolderTrigger) if self.surface == ActiveSurface::MailboxList => {
                self.handle_toggle_folder_dropdown()
            }
            Some(FocusTarget::AccountTrigger) if self.surface == ActiveSurface::MailboxList => {
                self.handle_toggle_account_popover()
            }
            Some(FocusTarget::OutboxRetryButton(outbox_id))
                if self.surface == ActiveSurface::MailboxList =>
            {
                self.handle_retry_outbox_requested(outbox_id)
            }
            Some(FocusTarget::ThreadDeleteButton(thread_id))
                if self.surface == ActiveSurface::MailboxList
                    && self.mailbox.folder == StandardFolder::Trash =>
            {
                if let Some(row) = self
                    .mailbox
                    .page
                    .rows
                    .iter()
                    .find(|r| r.thread_id == thread_id)
                {
                    let account_id = row.account_id.clone();
                    let subject = row.subject.clone();
                    self.handle_request_expunge_from_trash(account_id, thread_id, subject)
                } else {
                    self.restored_focus = None;
                    Task::none()
                }
            }
            _ => Task::none(),
        }
    }

    pub(super) fn view_modal_overlay<'a>(
        &'a self,
        modal: &'a ConfirmationModal,
    ) -> Element<'a, Message> {
        let scrim = container(
            center(opaque(self.view_confirmation_modal(modal))).padding(tokens::SPACE_4),
        )
        .width(Fill)
        .height(Fill)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SCRIM)),
            ..container::Style::default()
        });

        // Absorb wheel scrolling over the backdrop so underlying Preferences cannot scroll.
        let scrim_area = mouse_area(scrim).on_scroll(|_| Message::ModalScrollIgnored);
        if modal.busy {
            opaque(scrim_area)
        } else {
            opaque(scrim_area.on_press(Message::ModalDismissed))
        }
    }

    fn view_confirmation_modal<'a>(&'a self, modal: &'a ConfirmationModal) -> Element<'a, Message> {
        let cancel_focused = !modal.busy && modal.focused == ModalFocus::Cancel;
        let confirm_focused = !modal.busy && modal.focused == ModalFocus::Confirm;
        let tone = modal.tone();

        let cancel_btn = button(
            container(
                text(modal.cancel_label())
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font),
            )
            .center_x(Fill)
            .center_y(Fill),
        )
        .height(tokens::MIN_TAP_TARGET)
        .padding(Padding {
            top: tokens::SPACE_3,
            bottom: tokens::SPACE_3,
            left: tokens::SPACE_6,
            right: tokens::SPACE_6,
        })
        .style(move |_theme, status| modal_cancel_button_style(cancel_focused, status))
        .on_press_maybe((!modal.busy).then_some(Message::ModalDismissed));

        let confirm_btn = button(
            container(
                text(modal.confirm_label())
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font),
            )
            .center_x(Fill)
            .center_y(Fill),
        )
        .height(tokens::MIN_TAP_TARGET)
        .padding(Padding {
            top: tokens::SPACE_3,
            bottom: tokens::SPACE_3,
            left: tokens::SPACE_6,
            right: tokens::SPACE_6,
        })
        .style(move |_theme, status| match tone {
            ConfirmationTone::Danger => danger_pill_style(confirm_focused, status),
            ConfirmationTone::Primary => modal_primary_pill_style(confirm_focused, status),
        })
        .on_press_maybe((!modal.busy).then_some(Message::ModalConfirmed));

        let mut body_col = column![
            text(modal.title())
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            text(modal.body())
                .size(tokens::BODY_MD.size)
                .line_height(tokens::BODY_MD.line_height)
                .font(tokens::BODY_MD.font)
                .color(tokens::INK_SECONDARY),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill);

        if let Some(err_msg) = modal.error.as_deref() {
            body_col = body_col.push(inline_status_strip(
                icons::IconKind::Alert,
                err_msg,
                tokens::DANGER,
                tokens::DANGER_SOFT,
            ));
        }

        let actions = row![space().width(Fill), cancel_btn, confirm_btn]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill);

        body_col = body_col.push(actions);

        container(body_col)
            .width(Fill)
            .max_width(tokens::MODAL_MAX_WIDTH)
            .padding(tokens::SPACE_6)
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::SURFACE_PURE)),
                text_color: Some(tokens::INK_PRIMARY),
                border: Border {
                    color: tokens::BORDER_CONTROL,
                    width: tokens::HAIRLINE_WIDTH,
                    radius: tokens::RADIUS_MD.into(),
                },
                shadow: tokens::LAYER_3_SHADOW,
                snap: true,
            })
            .into()
    }
}

fn is_activate_key(key: &keyboard::Key) -> bool {
    matches!(
        key.as_ref(),
        keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Space)
            | keyboard::Key::Character(" ")
    )
}

pub(crate) fn map_modal_event(
    event: Event,
    _status: event::Status,
    _window_id: window::Id,
) -> Option<Message> {
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat,
        ..
    }) = event
    else {
        return None;
    };
    let no_cmd_mods = !modifiers.control() && !modifiers.alt() && !modifiers.logo();
    match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::Escape) if !repeat && no_cmd_mods => {
            Some(Message::ModalDismissed)
        }
        keyboard::Key::Named(keyboard::key::Named::Tab) if !repeat && no_cmd_mods => {
            Some(Message::ModalFocusToggled)
        }
        _ if !repeat && no_cmd_mods && is_activate_key(&key) => Some(Message::ModalActivateFocused),
        _ => None,
    }
}

pub(crate) fn map_restored_focus_event(
    event: Event,
    status: event::Status,
    _window_id: window::Id,
) -> Option<Message> {
    if matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_))) {
        return Some(Message::ClearRestoredFocus);
    }
    if status != event::Status::Ignored {
        return None;
    }
    match event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key,
            modifiers,
            repeat,
            ..
        }) => {
            let no_cmd_mods = !modifiers.control() && !modifiers.alt() && !modifiers.logo();
            if !repeat && no_cmd_mods && is_activate_key(&key) {
                Some(Message::ActivateRestoredFocus)
            } else if no_cmd_mods
                && matches!(
                    key.as_ref(),
                    keyboard::Key::Named(keyboard::key::Named::Tab | keyboard::key::Named::Escape)
                )
            {
                Some(Message::ClearRestoredFocus)
            } else {
                None
            }
        }
        _ => None,
    }
}
