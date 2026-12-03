//! Single-level confirmation modal state, keyboard focus trap, scrim overlay, and removal flow.

use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard;
use iced::mouse;
use iced::widget::{button, center, column, container, mouse_area, opaque, row, space, text};
use iced::{Alignment, Background, Border, Element, Fill, Padding, Task, window};
use mail_core::domain::{AccountId, AccountRemovalInspection};

use super::preferences::AccountRowStatus;
use super::widgets::{danger_pill_style, inline_status_strip, modal_cancel_button_style};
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
}

/// Underlying trigger that receives a restored `2px` focus ring when a modal or popover dismisses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusTarget {
    RemoveAccountButton(AccountId),
    FolderTrigger,
    AccountTrigger,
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
        }
    }

    pub fn cancel_label(&self) -> &'static str {
        "Cancel"
    }

    pub fn confirm_label(&self) -> &'static str {
        match &self.action {
            ConfirmationAction::RemoveAccount { .. } => "Remove",
        }
    }

    pub fn tone(&self) -> ConfirmationTone {
        match &self.action {
            ConfirmationAction::RemoveAccount { .. } => ConfirmationTone::Danger,
        }
    }

    pub fn targets_account(&self, account_id: &AccountId) -> bool {
        match &self.action {
            ConfirmationAction::RemoveAccount { account_id: id, .. } => id == account_id,
        }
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
        self.restored_focus = Some(return_focus);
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
