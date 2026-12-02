//! Mailbox Preferences and decoupled Sender Identities state, handlers, and views.

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use iced::widget::{
    button, column, container, pick_list, row, scrollable, space, text, text_input, tooltip,
};
use iced::{Alignment, Element, Fill, Padding, Task};
use mail_core::domain::{
    AccountId, AccountPreferenceUpdate, AccountSummary, SenderIdentityId, StandardFolder,
    SyncConnectivity, SyncInterval, validate_sender_identity_input,
};
use mail_core::presets::preset_for;

use super::modal::FocusTarget;
use super::sign_in::SignInForm;
use super::widgets::{
    IconButtonStyle, default_identity_badge, field_label, hairline_rule, inline_status_strip,
    input_style, pick_list_menu_style, pick_list_style, preset_button_style,
    secondary_button_style, tooltip_icon_button,
};
use super::{ActiveSurface, AppState, Message, format_user_error};
use crate::theme::{icons, tokens};

/// Inline connection test status displayed per account row in Mailbox Preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRowStatus {
    Connected,
    Error(String),
}

/// Inline per-account draft state for adding or mutating decoupled Sender Identities.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentityDraft {
    pub display_name: String,
    pub email_address: String,
    pub error: Option<String>,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AccountPickerOption {
    account_id: AccountId,
    label: String,
}

impl fmt::Display for AccountPickerOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

impl AppState {
    pub(super) fn handle_set_folder_mapping(
        &mut self,
        account_id: AccountId,
        standard_folder: StandardFolder,
        remote_folder_name: String,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.restored_focus = None;
        self.folder_mapping_error = None;
        let update = AccountPreferenceUpdate::SetFolderMapping {
            standard_folder,
            remote_folder_name: Some(remote_folder_name),
        };
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.update_account_preferences(&acct_for_task, update)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::FolderMappingUpdated(account_id, res),
        )
    }

    pub(super) fn handle_folder_mapping_updated(
        &mut self,
        account_id: AccountId,
        result: Result<AccountSummary, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        match result {
            Ok(summary) => {
                if let Some(slot) = self
                    .snapshot
                    .accounts
                    .iter_mut()
                    .find(|acct| acct.account_id == summary.account_id)
                {
                    *slot = summary;
                }
                self.folder_mapping_error = None;
                self.reload_snapshot_task()
            }
            Err(err_msg) => {
                if self
                    .selected_folders_account_summary()
                    .is_some_and(|a| a.account_id == account_id)
                {
                    self.folder_mapping_error = Some(err_msg);
                }
                Task::none()
            }
        }
    }

    pub(super) fn handle_set_sync_interval(
        &mut self,
        account_id: AccountId,
        sync_interval: SyncInterval,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.restored_focus = None;
        let update = AccountPreferenceUpdate::SetSyncInterval { sync_interval };
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.update_account_preferences(&acct_for_task, update)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::SyncIntervalUpdated(account_id, res),
        )
    }

    pub(super) fn handle_sync_interval_updated(
        &mut self,
        _account_id: AccountId,
        result: Result<AccountSummary, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        match result {
            Ok(summary) => {
                if let Some(slot) = self
                    .snapshot
                    .accounts
                    .iter_mut()
                    .find(|acct| acct.account_id == summary.account_id)
                {
                    *slot = summary;
                }
                self.reload_snapshot_task()
            }
            Err(err_msg) => {
                self.error_banner = Some(err_msg);
                Task::none()
            }
        }
    }

    pub(super) fn selected_folders_account_summary(&self) -> Option<&AccountSummary> {
        if let Some(sel) = &self.selected_folders_account
            && let Some(acct) = self.snapshot.accounts.iter().find(|a| &a.account_id == sel)
        {
            return Some(acct);
        }
        self.active_account()
    }

    pub(super) fn handle_open_add_account(&mut self) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.sign_in.connecting
            || self.snapshot.accounts.is_empty()
        {
            return Task::none();
        }
        self.restored_focus = None;
        self.inspecting_removal = None;
        self.reset_sign_in(SignInForm::for_add_from_preferences());
        self.error_banner = None;
        self.surface = ActiveSurface::SignIn;
        Task::none()
    }

    pub(super) fn handle_open_edit_account(&mut self, account_id: AccountId) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.sign_in.connecting
            || self.snapshot.accounts.is_empty()
        {
            return Task::none();
        }
        self.restored_focus = None;
        self.inspecting_removal = None;
        if let Some(form) = self
            .snapshot
            .accounts
            .iter()
            .find(|a| a.account_id == account_id)
            .map(SignInForm::for_edit)
        {
            self.reset_sign_in(form);
            self.error_banner = None;
            self.surface = ActiveSurface::SignIn;
        }
        Task::none()
    }

    pub(super) fn handle_test_account_connection(&mut self, account_id: AccountId) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.testing_accounts.contains_key(&account_id)
        {
            return Task::none();
        }
        self.restored_focus = None;
        let seq = self.next_test_seq(&account_id);
        self.testing_accounts.insert(account_id.clone(), seq);
        self.account_statuses.remove(&account_id);
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.test_account_connection(&acct_for_task)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::TestAccountConnectionCompleted(account_id, seq, res),
        )
    }

    pub(super) fn handle_test_account_connection_completed(
        &mut self,
        account_id: AccountId,
        seq: u64,
        result: Result<(), String>,
    ) -> Task<Message> {
        if self.test_seq.get(&account_id).copied() != Some(seq) {
            return Task::none();
        }
        if self.testing_accounts.get(&account_id).copied() == Some(seq) {
            self.testing_accounts.remove(&account_id);
        }
        if self.shutting_down {
            return Task::none();
        }
        if self
            .snapshot
            .accounts
            .iter()
            .any(|a| a.account_id == account_id)
        {
            let status = match result {
                Ok(()) => AccountRowStatus::Connected,
                Err(err) => AccountRowStatus::Error(err),
            };
            self.account_statuses.insert(account_id, status);
        }
        Task::none()
    }

    pub(super) fn handle_add_identity_submitted(&mut self, account_id: AccountId) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.restored_focus = None;
        let draft = self.identity_drafts.entry(account_id.clone()).or_default();
        if draft.busy {
            return Task::none();
        }
        if let Err(err) = validate_sender_identity_input(&draft.display_name, &draft.email_address)
        {
            draft.error = Some(format_user_error(&err));
            return Task::none();
        }
        draft.busy = true;
        draft.error = None;
        let update = AccountPreferenceUpdate::AddSenderIdentity {
            display_name: draft.display_name.clone(),
            email_address: draft.email_address.clone(),
        };
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.update_account_preferences(&acct_for_task, update)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::AccountPreferenceUpdated(account_id, true, res),
        )
    }

    pub(super) fn handle_set_default_identity(
        &mut self,
        account_id: AccountId,
        identity_id: SenderIdentityId,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.restored_focus = None;
        let draft = self.identity_drafts.entry(account_id.clone()).or_default();
        if draft.busy {
            return Task::none();
        }
        draft.busy = true;
        draft.error = None;
        let update = AccountPreferenceUpdate::SetDefaultSenderIdentity { identity_id };
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.update_account_preferences(&acct_for_task, update)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::AccountPreferenceUpdated(account_id, false, res),
        )
    }

    pub(super) fn handle_delete_identity(
        &mut self,
        account_id: AccountId,
        identity_id: SenderIdentityId,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.restored_focus = None;
        let draft = self.identity_drafts.entry(account_id.clone()).or_default();
        if draft.busy {
            return Task::none();
        }
        draft.busy = true;
        draft.error = None;
        let update = AccountPreferenceUpdate::DeleteSenderIdentity {
            identity_id,
            promote_default_to: None,
        };
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.update_account_preferences(&acct_for_task, update)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::AccountPreferenceUpdated(account_id, false, res),
        )
    }

    pub(super) fn handle_account_preference_updated(
        &mut self,
        account_id: AccountId,
        clear_draft: bool,
        result: Result<AccountSummary, String>,
    ) -> Task<Message> {
        if let Some(draft) = self.identity_drafts.get_mut(&account_id) {
            draft.busy = false;
        }
        if self.shutting_down {
            return Task::none();
        }
        match result {
            Ok(summary) => {
                if let Some(slot) = self
                    .snapshot
                    .accounts
                    .iter_mut()
                    .find(|acct| acct.account_id == summary.account_id)
                {
                    *slot = summary;
                }
                if clear_draft
                    && let Some(draft) = self.identity_drafts.get_mut(&account_id)
                {
                    draft.display_name.clear();
                    draft.email_address.clear();
                    draft.error = None;
                }
                self.reload_snapshot_task()
            }
            Err(err_msg) => {
                if self
                    .snapshot
                    .accounts
                    .iter()
                    .any(|a| a.account_id == account_id)
                {
                    self.identity_drafts.entry(account_id).or_default().error = Some(err_msg);
                }
                Task::none()
            }
        }
    }

    pub(super) fn view_preferences(&self) -> Element<'_, Message> {
        let icon_btn_size = tokens::icon_button_size(self.window_width);
        let modal_open = self.modal.is_some();
        let inspecting = self.inspecting_removal.is_some();

        let back_btn = tooltip_icon_button(
            icons::IconKind::Back,
            icons::ICON_SIZE,
            icon_btn_size,
            "Back",
            IconButtonStyle::Normal { active: false },
            (!modal_open).then_some(Message::BackToInbox),
            tooltip::Position::Bottom,
        );

        let header = row![
            back_btn,
            text("Preferences")
                .size(tokens::HEADLINE_LG.size)
                .line_height(tokens::HEADLINE_LG.line_height)
                .font(tokens::HEADLINE_LG.font)
                .color(tokens::INK_PRIMARY),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        let add_account_btn = tooltip_icon_button(
            icons::IconKind::Add,
            icons::ICON_SIZE,
            icon_btn_size,
            "Add account",
            IconButtonStyle::Normal { active: false },
            (!modal_open).then_some(Message::OpenAddAccount),
            tooltip::Position::Bottom,
        );

        let accounts_header = row![
            text("Accounts")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
            add_account_btn,
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        let mut accounts_col = column![accounts_header, hairline_rule()]
            .spacing(tokens::SPACE_3)
            .width(Fill);

        for acct in &self.snapshot.accounts {
            let from_email = acct
                .sender_identities
                .iter()
                .find(|id| id.is_default)
                .or_else(|| acct.sender_identities.first())
                .map(|id| id.email_address.as_str())
                .unwrap_or(acct.imap_username.as_str());
            let provider_label = preset_for(acct.provider_kind).label;
            let is_testing = self.testing_accounts.contains_key(&acct.account_id);
            let is_expanded = self.expanded_identities.contains(&acct.account_id);
            let remove_disabled = self.shutting_down || modal_open || inspecting;
            let remove_focused = !modal_open
                && self.restored_focus.as_ref()
                    == Some(&FocusTarget::RemoveAccountButton(acct.account_id.clone()));

            let test_btn = tooltip_icon_button(
                icons::IconKind::Test,
                icons::ICON_SIZE,
                icon_btn_size,
                "Test",
                IconButtonStyle::Normal { active: false },
                (!is_testing && !modal_open)
                    .then(|| Message::TestAccountConnection(acct.account_id.clone())),
                tooltip::Position::Bottom,
            );

            let edit_btn = button(
                text("Edit")
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font),
            )
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| secondary_button_style(status))
            .on_press_maybe(
                (!modal_open).then(|| Message::OpenEditAccount(acct.account_id.clone())),
            );

            let identities_btn = tooltip_icon_button(
                icons::IconKind::Identities,
                icons::ICON_SIZE,
                icon_btn_size,
                "Identities",
                IconButtonStyle::Normal {
                    active: is_expanded,
                },
                (!modal_open).then(|| Message::ToggleIdentities(acct.account_id.clone())),
                tooltip::Position::Bottom,
            );

            let remove_btn = tooltip_icon_button(
                icons::IconKind::Delete,
                icons::ICON_SIZE,
                icon_btn_size,
                "Remove",
                IconButtonStyle::Danger {
                    focused: remove_focused,
                },
                (!remove_disabled)
                    .then(|| Message::RequestRemoveAccount(acct.account_id.clone())),
                tooltip::Position::Bottom,
            );

            let acct_row = row![
                column![
                    row![
                        text(acct.display_name.as_str())
                            .size(tokens::LABEL_LG.size)
                            .line_height(tokens::LABEL_LG.line_height)
                            .font(tokens::LABEL_LG.font)
                            .color(tokens::INK_PRIMARY),
                        text(provider_label)
                            .size(tokens::LABEL_MD.size)
                            .line_height(tokens::LABEL_MD.line_height)
                            .font(tokens::LABEL_MD.font)
                            .color(tokens::INK_MUTED),
                    ]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Center),
                    text(from_email)
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                ]
                .spacing(tokens::SPACE_1)
                .width(Fill),
                row![test_btn, edit_btn, identities_btn, remove_btn]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Center),
            ]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill);

            let mut row_block = column![acct_row].spacing(tokens::SPACE_2).width(Fill);

            if is_testing {
                row_block = row_block.push(
                    text("Testing...")
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_MUTED),
                );
            } else if let Some(status) = self.account_statuses.get(&acct.account_id) {
                let status_view = match status {
                    AccountRowStatus::Connected => inline_status_strip(
                        icons::IconKind::Check,
                        "Connected",
                        tokens::SUCCESS,
                        tokens::SUCCESS_SOFT,
                    ),
                    AccountRowStatus::Error(err_msg) => inline_status_strip(
                        icons::IconKind::Alert,
                        err_msg.as_str(),
                        tokens::DANGER,
                        tokens::DANGER_SOFT,
                    ),
                };
                row_block = row_block.push(status_view);
            } else if self
                .sync_statuses
                .get(&acct.account_id)
                .is_some_and(|s| s.missing_credentials)
            {
                row_block = row_block.push(inline_status_strip(
                    icons::IconKind::Alert,
                    "Missing credentials",
                    tokens::DANGER,
                    tokens::DANGER_SOFT,
                ));
            }

            if is_expanded {
                row_block = row_block.push(self.view_identities_disclosure(acct, icon_btn_size));
            }

            accounts_col = accounts_col.push(row_block).push(hairline_rule());
        }

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_6);
        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }
        body = body.push(accounts_col);
        if let Some(folders_section) = self.view_folders_section(modal_open) {
            body = body.push(folders_section);
        }
        if !self.snapshot.accounts.is_empty() {
            body = body.push(self.view_sync_section(modal_open));
        }
        let body = body.width(Fill);

        scrollable(
            container(body).width(Fill).padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_12,
                left: gutter_x,
                right: gutter_x,
            }),
        )
        .width(Fill)
        .height(Fill)
        .into()
    }

    fn view_identities_disclosure<'a>(
        &'a self,
        acct: &'a AccountSummary,
        icon_btn_size: f32,
    ) -> Element<'a, Message> {
        let draft = self.identity_drafts.get(&acct.account_id);
        let draft_name = draft.map(|d| d.display_name.as_str()).unwrap_or("");
        let draft_email = draft.map(|d| d.email_address.as_str()).unwrap_or("");
        let draft_error = draft.and_then(|d| d.error.as_deref());
        let draft_busy = draft.is_some_and(|d| d.busy) || self.modal.is_some();

        let mut disclosure = column![
            hairline_rule(),
            text("Identities")
                .size(tokens::LABEL_SM.size)
                .line_height(tokens::LABEL_SM.line_height)
                .font(tokens::LABEL_SM.font)
                .color(tokens::INK_MUTED),
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        for ident in &acct.sender_identities {
            let mut ident_row = row![
                column![
                    text(ident.display_name.as_str())
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_PRIMARY),
                    text(ident.email_address.as_str())
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                ]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill);

            if ident.is_default {
                ident_row = ident_row.push(default_identity_badge());
            } else {
                let set_default_btn = button(
                    text("Set default")
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font),
                )
                .padding(Padding {
                    top: tokens::SPACE_1,
                    bottom: tokens::SPACE_1,
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(|_theme, status| secondary_button_style(status))
                .on_press_maybe((!draft_busy).then(|| {
                    Message::SetDefaultIdentity(
                        acct.account_id.clone(),
                        ident.identity_id.clone(),
                    )
                }));

                let delete_btn = tooltip_icon_button(
                    icons::IconKind::Delete,
                    icons::ICON_SIZE_SM,
                    icon_btn_size,
                    "Delete",
                    IconButtonStyle::Danger { focused: false },
                    (!draft_busy).then(|| {
                        Message::DeleteIdentity(
                            acct.account_id.clone(),
                            ident.identity_id.clone(),
                        )
                    }),
                    tooltip::Position::Bottom,
                );

                ident_row = ident_row.push(
                    row![set_default_btn, delete_btn]
                        .spacing(tokens::SPACE_2)
                        .align_y(Alignment::Center),
                );
            }

            disclosure = disclosure.push(ident_row).push(hairline_rule());
        }

        if let Some(err_msg) = draft_error {
            disclosure = disclosure.push(inline_status_strip(
                icons::IconKind::Alert,
                err_msg,
                tokens::DANGER,
                tokens::DANGER_SOFT,
            ));
        }

        let acct_id_name = acct.account_id.clone();
        let acct_id_email = acct.account_id.clone();
        let acct_id_submit_a = acct.account_id.clone();
        let acct_id_submit_b = acct.account_id.clone();
        let acct_id_btn = acct.account_id.clone();

        let mut name_input = text_input("", draft_name)
            .font(tokens::BODY_MD.font)
            .size(tokens::BODY_MD.size)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| input_style(status));
        if !draft_busy {
            name_input = name_input
                .on_input(move |val| Message::IdentityDraftNameChanged(acct_id_name.clone(), val))
                .on_submit(Message::AddIdentitySubmitted(acct_id_submit_a));
        }

        let mut email_input = text_input("alias@domain.example", draft_email)
            .font(tokens::BODY_MD.font)
            .size(tokens::BODY_MD.size)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| input_style(status));
        if !draft_busy {
            email_input = email_input
                .on_input(move |val| {
                    Message::IdentityDraftEmailChanged(acct_id_email.clone(), val)
                })
                .on_submit(Message::AddIdentitySubmitted(acct_id_submit_b));
        }

        let add_btn = button(
            container(
                text("Add")
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font),
            )
            .center_x(Fill)
            .center_y(Fill),
        )
        .height(tokens::INPUT_HEIGHT)
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_4,
            right: tokens::SPACE_4,
        })
        .style(|_theme, status| secondary_button_style(status))
        .on_press_maybe((!draft_busy).then(|| Message::AddIdentitySubmitted(acct_id_btn)));

        let add_row = row![
            column![field_label("Name"), name_input]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            column![field_label("From"), email_input]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            add_btn,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::End)
        .width(Fill);

        disclosure = disclosure.push(add_row);

        container(disclosure)
            .width(Fill)
            .padding(Padding {
                top: tokens::SPACE_1,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_6,
                right: 0.0,
            })
            .into()
    }

    fn view_folders_section(&self, modal_open: bool) -> Option<Element<'_, Message>> {
        let acct = self.selected_folders_account_summary()?;
        let mut header = row![
            text("Folders")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        // Disclose Account selector only when >= 2 Accounts exist.
        if self.snapshot.accounts.len() >= 2 {
            if modal_open {
                header = header.push(
                    container(
                        text(acct.display_name.as_str())
                            .size(tokens::LABEL_MD.size)
                            .font(tokens::LABEL_MD.font)
                            .color(tokens::INK_MUTED),
                    )
                    .padding(Padding {
                        top: tokens::SPACE_2,
                        bottom: tokens::SPACE_2,
                        left: tokens::SPACE_3,
                        right: tokens::SPACE_3,
                    }),
                );
            } else {
                let options: Vec<AccountPickerOption> = self
                    .snapshot
                    .accounts
                    .iter()
                    .map(|a| AccountPickerOption {
                        account_id: a.account_id.clone(),
                        label: a.display_name.clone(),
                    })
                    .collect();
                let selected = Some(AccountPickerOption {
                    account_id: acct.account_id.clone(),
                    label: acct.display_name.clone(),
                });
                let picker = pick_list(options, selected, |opt| {
                    Message::SelectFoldersAccount(opt.account_id)
                })
                .text_size(tokens::LABEL_MD.size)
                .font(tokens::LABEL_MD.font)
                .padding(Padding {
                    top: tokens::SPACE_2,
                    bottom: tokens::SPACE_2,
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(|_theme, status| pick_list_style(status))
                .menu_style(|_theme| pick_list_menu_style());
                header = header.push(picker);
            }
        }

        let preset = preset_for(acct.provider_kind).folder_fallbacks;
        let mut base_options: BTreeSet<String> = acct
            .remote_folders
            .iter()
            .filter(|name| !name.eq_ignore_ascii_case("INBOX"))
            .cloned()
            .collect();
        for fallback in [preset.sent, preset.archive, preset.trash, preset.junk] {
            if !fallback.is_empty() && !fallback.eq_ignore_ascii_case("INBOX") {
                base_options.insert(fallback.to_owned());
            }
        }
        for mapping in &acct.folder_mappings {
            if mapping.standard_folder != StandardFolder::Inbox
                && !mapping.remote_folder_name.eq_ignore_ascii_case("INBOX")
            {
                base_options.insert(mapping.remote_folder_name.clone());
            }
        }
        let all_options: Vec<String> = base_options.into_iter().collect();

        let make_dropdown = |folder: StandardFolder| -> Element<'_, Message> {
            let current = acct
                .folder_mappings
                .iter()
                .find(|m| m.standard_folder == folder)
                .map(|m| m.remote_folder_name.clone())
                .or_else(|| {
                    let fb = match folder {
                        StandardFolder::Sent => preset.sent,
                        StandardFolder::Archive => preset.archive,
                        StandardFolder::Trash => preset.trash,
                        StandardFolder::Junk => preset.junk,
                        StandardFolder::Inbox | StandardFolder::Drafts => "",
                    };
                    (!fb.is_empty()).then(|| fb.to_owned())
                });
            let acct_id = acct.account_id.clone();
            let picker = pick_list(all_options.clone(), current, move |selected_remote| {
                Message::SetFolderMapping(acct_id.clone(), folder, selected_remote)
            })
            .placeholder("Select folder")
            .width(Fill)
            .text_size(tokens::BODY_SM.size)
            .font(tokens::BODY_SM.font)
            .padding(Padding {
                top: tokens::SPACE_2,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| pick_list_style(status))
            .menu_style(|_theme| pick_list_menu_style());

            let control: Element<'_, Message> = if modal_open {
                container(
                    text(
                        acct.folder_mappings
                            .iter()
                            .find(|m| m.standard_folder == folder)
                            .map(|m| m.remote_folder_name.as_str())
                            .unwrap_or("Unmapped"),
                    )
                    .size(tokens::BODY_SM.size)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_MUTED),
                )
                .padding(tokens::SPACE_2)
                .width(Fill)
                .into()
            } else {
                picker.into()
            };

            column![field_label(folder.label()), control]
                .spacing(tokens::SPACE_1)
                .width(Fill)
                .into()
        };

        let grid: Element<'_, Message> = if self.window_width <= tokens::NARROW_SNAP_BREAKPOINT {
            column![
                row![
                    make_dropdown(StandardFolder::Sent),
                    make_dropdown(StandardFolder::Archive),
                ]
                .spacing(tokens::SPACE_3)
                .width(Fill),
                row![
                    make_dropdown(StandardFolder::Trash),
                    make_dropdown(StandardFolder::Junk),
                ]
                .spacing(tokens::SPACE_3)
                .width(Fill),
            ]
            .spacing(tokens::SPACE_3)
            .width(Fill)
            .into()
        } else {
            row![
                make_dropdown(StandardFolder::Sent),
                make_dropdown(StandardFolder::Archive),
                make_dropdown(StandardFolder::Trash),
                make_dropdown(StandardFolder::Junk),
            ]
            .spacing(tokens::SPACE_3)
            .width(Fill)
            .into()
        };

        let mut section = column![header, hairline_rule(), grid]
            .spacing(tokens::SPACE_3)
            .width(Fill);

        if let Some(err_msg) = self.folder_mapping_error.as_deref() {
            section = section.push(inline_status_strip(
                icons::IconKind::Alert,
                err_msg,
                tokens::DANGER,
                tokens::DANGER_SOFT,
            ));
        }

        Some(section.into())
    }

    fn view_sync_section(&self, modal_open: bool) -> Element<'_, Message> {
        let mut section = column![
            text("Sync")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            hairline_rule(),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill);

        for acct in &self.snapshot.accounts {
            let status_note = self.sync_statuses.get(&acct.account_id).and_then(|s| {
                if s.missing_credentials {
                    Some(("Missing credentials", tokens::DANGER))
                } else {
                    match s.connectivity {
                        SyncConnectivity::Syncing => Some(("Syncing", tokens::PRIMARY_STRONG)),
                        SyncConnectivity::Offline => Some(("Offline", tokens::WARNING)),
                        SyncConnectivity::ManualPaused => Some(("Paused", tokens::INK_MUTED)),
                        SyncConnectivity::Online => None,
                    }
                }
            });

            let mut left = row![
                text(acct.display_name.as_str())
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font)
                    .color(tokens::INK_PRIMARY),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill);

            if let Some((note, color)) = status_note {
                left = left.push(
                    text(note)
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(color),
                );
            }

            let mut cadence_row = row![].spacing(tokens::SPACE_1).align_y(Alignment::Center);
            for interval in SyncInterval::ALL {
                let active = acct.sync_interval == interval;
                let acct_id = acct.account_id.clone();
                let btn = button(
                    text(interval.label())
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font),
                )
                .padding(Padding {
                    top: tokens::SPACE_2,
                    bottom: tokens::SPACE_2,
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(move |_theme, status| preset_button_style(active, status))
                .on_press_maybe(
                    (!modal_open && !self.shutting_down)
                        .then(|| Message::SetSyncInterval(acct_id, interval)),
                );
                cadence_row = cadence_row.push(btn);
            }

            let sync_row = row![left, cadence_row]
                .spacing(tokens::SPACE_3)
                .align_y(Alignment::Center)
                .width(Fill);

            section = section.push(sync_row).push(hairline_rule());
        }

        section.into()
    }
}
