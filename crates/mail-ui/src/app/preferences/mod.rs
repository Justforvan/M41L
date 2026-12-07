//! Mailbox Preferences and decoupled Sender Identities state, handlers, and views.

mod view;

#[cfg(test)]
pub(crate) use self::view::preferences_folder_grid_columns;

use std::collections::BTreeSet;
use std::fmt;
use std::sync::Arc;

use iced::Task;
use mail_core::domain::{
    AccountId, AccountPreferenceUpdate, AccountSummary, AppSettings, SenderIdentityId,
    StandardFolder, SyncInterval, validate_sender_identity_input,
};
use mail_core::presets::preset_for;

use super::sign_in::SignInForm;
use super::{ActiveSurface, AppState, Message, format_user_error};
use crate::app::onboarding::EntrySurface;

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

/// Sorted non-INBOX remote folder choices shared by the folder pick lists and keyboard cycling.
pub(super) fn folder_picker_options(acct: &AccountSummary) -> Vec<String> {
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
    base_options.into_iter().collect()
}

/// Resolves the currently displayed remote folder value for `folder` (explicit mapping or preset fallback).
pub(super) fn current_folder_mapping(
    acct: &AccountSummary,
    folder: StandardFolder,
) -> Option<String> {
    let preset = preset_for(acct.provider_kind).folder_fallbacks;
    acct.folder_mappings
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
        })
}

impl AppState {
    pub(super) fn handle_select_folders_account(&mut self, account_id: AccountId) -> Task<Message> {
        if self.modal.is_none() {
            self.selected_folders_account = Some(account_id);
            self.folder_mapping_error = None;
        }
        Task::none()
    }

    pub(super) fn handle_cycle_folders_account(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.snapshot.accounts.len() < 2 {
            return Task::none();
        }
        let current_idx = self
            .selected_folders_account_summary()
            .and_then(|acct| {
                self.snapshot
                    .accounts
                    .iter()
                    .position(|a| a.account_id == acct.account_id)
            })
            .unwrap_or(0);
        let next_idx = (current_idx + 1) % self.snapshot.accounts.len();
        let next_id = self.snapshot.accounts[next_idx].account_id.clone();
        self.handle_select_folders_account(next_id)
    }

    pub(super) fn handle_cycle_folder_mapping(
        &mut self,
        standard_folder: StandardFolder,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let Some(acct) = self.selected_folders_account_summary().cloned() else {
            return Task::none();
        };
        let options = folder_picker_options(&acct);
        if options.is_empty() {
            return Task::none();
        }
        let current = current_folder_mapping(&acct, standard_folder);
        let next_idx = match current
            .as_deref()
            .and_then(|cur| options.iter().position(|opt| opt == cur))
        {
            Some(idx) => (idx + 1) % options.len(),
            None => 0,
        };
        let next_remote = options[next_idx].clone();
        if options.len() == 1
            && acct.folder_mappings.iter().any(|m| {
                m.standard_folder == standard_folder && m.remote_folder_name == next_remote
            })
        {
            return Task::none();
        }
        self.handle_set_folder_mapping(acct.account_id, standard_folder, next_remote)
    }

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

    pub(super) fn handle_set_notifications_enabled(
        &mut self,
        account_id: AccountId,
        enabled: bool,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.restored_focus = None;
        let update = AccountPreferenceUpdate::SetNotificationsEnabled { enabled };
        let core = Arc::clone(&self.core);
        let acct_for_task = account_id.clone();
        Task::perform(
            async move {
                core.update_account_preferences(&acct_for_task, update)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::NotificationsEnabledUpdated(account_id, enabled, res),
        )
    }

    pub(super) fn handle_notifications_enabled_updated(
        &mut self,
        _account_id: AccountId,
        _enabled: bool,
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
            Err(err) => {
                self.error_banner = Some(err);
                Task::none()
            }
        }
    }

    pub(super) fn handle_set_global_notifications_enabled(
        &mut self,
        enabled: bool,
    ) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        self.restored_focus = None;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.set_global_notifications_enabled(enabled)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            Message::GlobalNotificationsEnabledUpdated,
        )
    }

    pub(super) fn handle_global_notifications_enabled_updated(
        &mut self,
        result: Result<AppSettings, String>,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        match result {
            Ok(settings) => {
                self.snapshot.settings = settings;
                self.reload_snapshot_task()
            }
            Err(err) => {
                self.error_banner = Some(err);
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
        self.error_banner = None;
        self.start_add_account_onboarding(EntrySurface::PreferencesAdd)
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

    pub(super) fn handle_test_account_connection(
        &mut self,
        account_id: AccountId,
    ) -> Task<Message> {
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
                if clear_draft && let Some(draft) = self.identity_drafts.get_mut(&account_id) {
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
}
