//! Mailbox Preferences stop builder.

use mail_core::domain::{StandardFolder, SyncInterval};

use super::{FocusStop, PreferencesFocus, SurfaceFocus, identity_input_id, stop};
use crate::app::{AppState, Message};

impl AppState {
    pub(super) fn preferences_focus_stops(&self) -> Vec<FocusStop> {
        let mut stops = vec![
            stop(
                SurfaceFocus::Preferences(PreferencesFocus::Back),
                Message::BackToInbox,
            ),
            stop(
                SurfaceFocus::Preferences(PreferencesFocus::AddAccount),
                Message::OpenAddAccount,
            ),
        ];

        for account in &self.snapshot.accounts {
            let id = account.account_id.clone();
            if !self.testing_accounts.contains_key(&id) {
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::Test(id.clone())),
                    Message::TestAccountConnection(id.clone()),
                ));
            }
            stops.push(stop(
                SurfaceFocus::Preferences(PreferencesFocus::Edit(id.clone())),
                Message::OpenEditAccount(id.clone()),
            ));
            stops.push(stop(
                SurfaceFocus::Preferences(PreferencesFocus::Identities(id.clone())),
                Message::ToggleIdentities(id.clone()),
            ));
            if self.inspecting_removal.is_none() {
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::Remove(id.clone())),
                    Message::RequestRemoveAccount(id.clone()),
                ));
            }

            if !self.expanded_identities.contains(&id) {
                continue;
            }
            let draft_busy = self
                .identity_drafts
                .get(&id)
                .is_some_and(|draft| draft.busy);
            if draft_busy {
                continue;
            }
            for identity in &account.sender_identities {
                if identity.is_default {
                    continue;
                }
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::SetDefault(
                        id.clone(),
                        identity.identity_id.clone(),
                    )),
                    Message::SetDefaultIdentity(id.clone(), identity.identity_id.clone()),
                ));
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::DeleteIdentity(
                        id.clone(),
                        identity.identity_id.clone(),
                    )),
                    Message::DeleteIdentity(id.clone(), identity.identity_id.clone()),
                ));
            }
            stops.push(FocusStop {
                target: SurfaceFocus::Preferences(PreferencesFocus::IdentityName(id.clone())),
                activate: None,
                text_id: Some(identity_input_id("name", &id)),
            });
            stops.push(FocusStop {
                target: SurfaceFocus::Preferences(PreferencesFocus::IdentityEmail(id.clone())),
                activate: None,
                text_id: Some(identity_input_id("email", &id)),
            });
            stops.push(stop(
                SurfaceFocus::Preferences(PreferencesFocus::AddIdentity(id.clone())),
                Message::AddIdentitySubmitted(id.clone()),
            ));
        }

        if let Some(_account) = self.selected_folders_account_summary() {
            if self.snapshot.accounts.len() >= 2 {
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::FoldersAccount),
                    Message::CycleFoldersAccount,
                ));
            }
            for folder in [
                StandardFolder::Sent,
                StandardFolder::Archive,
                StandardFolder::Trash,
                StandardFolder::Junk,
            ] {
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::FolderPicker(folder)),
                    Message::CycleFolderMapping(folder),
                ));
            }
        }

        for account in &self.snapshot.accounts {
            for interval in SyncInterval::ALL {
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::SyncInterval(
                        account.account_id.clone(),
                        interval,
                    )),
                    Message::SetSyncInterval(account.account_id.clone(), interval),
                ));
            }
        }

        if !self.snapshot.accounts.is_empty() {
            stops.push(stop(
                SurfaceFocus::Preferences(PreferencesFocus::GlobalNotifications),
                Message::SetGlobalNotificationsEnabled(
                    !self.snapshot.settings.global_notifications_enabled,
                ),
            ));
            for account in &self.snapshot.accounts {
                stops.push(stop(
                    SurfaceFocus::Preferences(PreferencesFocus::AccountNotifications(
                        account.account_id.clone(),
                    )),
                    Message::SetNotificationsEnabled(
                        account.account_id.clone(),
                        !account.notifications_enabled,
                    ),
                ));
            }
        }
        stops
    }
}
