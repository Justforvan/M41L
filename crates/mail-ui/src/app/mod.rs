//! MVU application state, `CoreHandle` event subscriptions, Light Calm surfaces, and shutdown hook.

mod mailbox_list;
mod modal;
mod preferences;
mod sign_in;
mod widgets;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use iced::event;
use iced::futures::{SinkExt, Stream};
use iced::widget::{container, scrollable, stack};
use iced::{Background, Element, Fill, Size, Subscription, Task, Theme, stream, window};

use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountRemovalInspection, AccountSummary, AccountUnreadCount, AppSnapshot,
    FolderCounts, MailboxScope, ProviderKind, SenderIdentityId, StandardFolder, SyncInterval,
    SyncStatus, ThreadId, ThreadListPage, ThreadTriageAction, TlsMode, TriageOutcome,
};
use mail_core::error::CoreError;
use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};

use self::mailbox_list::{MailboxListState, map_floating_menu_event, map_mailbox_row_key_event};
use self::modal::{
    ConfirmationAction, ConfirmationModal, FocusTarget, map_modal_event, map_restored_focus_event,
};
use self::preferences::{AccountRowStatus, IdentityDraft};
use self::sign_in::{SignInForm, SignInMode};
use crate::theme::tokens;

/// Top-level single-canvas surfaces in M41L.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSurface {
    SignIn,
    MailboxList,
    Preferences,
}

/// Formats `CoreError` into terse Rule 4 user-facing copy without leaking internal IDs.
pub(crate) fn format_user_error(err: &CoreError) -> String {
    match err {
        CoreError::MissingCredentials { .. } => String::from("Missing credentials"),
        other => other.to_string(),
    }
}

/// Root Iced MVU application state.
pub struct AppState {
    core: Arc<CoreHandle>,
    snapshot: AppSnapshot,
    surface: ActiveSurface,
    sign_in: SignInForm,
    sign_in_seq: u64,
    error_banner: Option<String>,
    snapshot_seq: u64,
    shutting_down: bool,
    window_width: f32,
    test_seq: HashMap<AccountId, u64>,
    testing_accounts: HashMap<AccountId, u64>,
    account_statuses: HashMap<AccountId, AccountRowStatus>,
    sync_statuses: HashMap<AccountId, SyncStatus>,
    selected_folders_account: Option<AccountId>,
    folder_mapping_error: Option<String>,
    expanded_identities: HashSet<AccountId>,
    identity_drafts: HashMap<AccountId, IdentityDraft>,
    modal: Option<ConfirmationModal>,
    inspecting_removal: Option<(AccountId, u64)>,
    removal_inspect_seq: u64,
    restored_focus: Option<FocusTarget>,
    mailbox: MailboxListState,
}

/// Messages driving `AppState` transitions.
#[derive(Debug, Clone)]
pub enum Message {
    WindowResized(Size),
    CloseRequested(window::Id),
    ShutdownCompleted(window::Id, Result<(), String>),
    CoreControl(CoreEvent),
    CoreRefresh(RefreshSignal),
    SnapshotLoaded(u64, Result<AppSnapshot, String>),
    SelectPreset(ProviderKind),
    EmailChanged(String),
    PasswordChanged(SecretString),
    DisplayNameChanged(String),
    FromEmailChanged(String),
    ToggleServers,
    ImapHostChanged(String),
    ImapPortChanged(String),
    ImapTlsModeSelected(TlsMode),
    ImapUsernameChanged(String),
    SmtpHostChanged(String),
    SmtpPortChanged(String),
    SmtpTlsModeSelected(TlsMode),
    SmtpUsernameChanged(String),
    ConnectSubmitted,
    CancelSignIn,
    AddAccountCompleted(u64, Result<AccountSummary, String>),
    UpdateAccountCompleted(u64, Result<AccountSummary, String>),
    OpenPreferences,
    BackToInbox,
    OpenAddAccount,
    OpenEditAccount(AccountId),
    TestAccountConnection(AccountId),
    TestAccountConnectionCompleted(AccountId, u64, Result<(), String>),
    ToggleIdentities(AccountId),
    IdentityDraftNameChanged(AccountId, String),
    IdentityDraftEmailChanged(AccountId, String),
    AddIdentitySubmitted(AccountId),
    SetDefaultIdentity(AccountId, SenderIdentityId),
    DeleteIdentity(AccountId, SenderIdentityId),
    AccountPreferenceUpdated(AccountId, bool, Result<AccountSummary, String>),
    RequestRemoveAccount(AccountId),
    AccountRemovalInspected(AccountId, u64, Result<AccountRemovalInspection, String>),
    ModalDismissed,
    ModalFocusToggled,
    ModalActivateFocused,
    ModalConfirmed,
    ModalScrollIgnored,
    RemoveAccountCompleted(AccountId, Result<(), String>),
    ActivateRestoredFocus,
    ClearRestoredFocus,
    ManualSyncRequested,
    ManualSyncCompleted(Result<(), String>),
    SelectFoldersAccount(AccountId),
    SetFolderMapping(AccountId, StandardFolder, String),
    FolderMappingUpdated(AccountId, Result<AccountSummary, String>),
    SetSyncInterval(AccountId, SyncInterval),
    SyncIntervalUpdated(AccountId, Result<AccountSummary, String>),
    ToggleFolderDropdown,
    ToggleAccountPopover,
    CloseFloatingMenu,
    FloatingMenuMove(isize),
    FloatingMenuActivate,
    SelectFolder(StandardFolder),
    SelectMailboxScope(MailboxScope),
    AccountPopoverAddAccount,
    MailboxScrolled(scrollable::Viewport),
    LogoScrollToTop,
    ComposeRequested,
    DismissComposeNotice,
    ThreadPageLoaded(u64, Result<ThreadListPage, String>),
    MailboxCountsLoaded(u64, Result<(FolderCounts, Vec<AccountUnreadCount>), String>),
    ThreadRowHovered(ThreadId),
    ThreadRowHoverExited(ThreadId),
    MailboxFocusRowMove(isize),
    MailboxFocusTriageMove(isize),
    MailboxActivateFocusedTriage,
    MailboxClearRowFocus,
    ThreadTriageRequested(AccountId, ThreadId, ThreadTriageAction),
    ThreadTriageCompleted(Result<TriageOutcome, String>),
    RequestExpungeFromTrash {
        account_id: AccountId,
        thread_id: ThreadId,
        subject: String,
    },
    ExpungeFromTrashCompleted(ThreadId, Result<TriageOutcome, String>),
    SearchQueryChanged(String),
    ClearSearchQuery,
    ToggleUnreadFilter,
    ToggleStarredFilter,
    ResetMailboxFilters,
}

impl AppState {
    /// Initializes `AppState` directly from the pre-loaded `CoreHandle` and initial SQLite snapshot.
    pub fn new(core: Arc<CoreHandle>, snapshot: AppSnapshot) -> (Self, Task<Message>) {
        let surface = if snapshot.accounts.is_empty() {
            ActiveSurface::SignIn
        } else {
            ActiveSurface::MailboxList
        };
        let mut state = Self {
            core,
            snapshot,
            surface,
            sign_in: SignInForm::new(),
            sign_in_seq: 0,
            error_banner: None,
            snapshot_seq: 0,
            shutting_down: false,
            window_width: tokens::DEFAULT_WINDOW_WIDTH,
            test_seq: HashMap::new(),
            testing_accounts: HashMap::new(),
            account_statuses: HashMap::new(),
            sync_statuses: HashMap::new(),
            selected_folders_account: None,
            folder_mapping_error: None,
            expanded_identities: HashSet::new(),
            identity_drafts: HashMap::new(),
            modal: None,
            inspecting_removal: None,
            removal_inspect_seq: 0,
            restored_focus: None,
            mailbox: MailboxListState::new(),
        };
        let init_task = if state.surface == ActiveSurface::MailboxList {
            state.reload_mailbox_data_task()
        } else {
            Task::none()
        };
        (state, init_task)
    }

    fn apply_account_removed(&mut self, account_id: &AccountId) {
        self.snapshot
            .accounts
            .retain(|acct| &acct.account_id != account_id);
        if self.snapshot.settings.default_account_id.as_ref() == Some(account_id) {
            self.snapshot.settings.default_account_id = self
                .snapshot
                .accounts
                .first()
                .map(|acct| acct.account_id.clone());
        }

        self.test_seq.remove(account_id);
        self.testing_accounts.remove(account_id);
        self.account_statuses.remove(account_id);
        self.sync_statuses.remove(account_id);
        if self.selected_folders_account.as_ref() == Some(account_id) {
            self.selected_folders_account = None;
            self.folder_mapping_error = None;
        }
        self.expanded_identities.remove(account_id);
        self.identity_drafts.remove(account_id);

        if self
            .inspecting_removal
            .as_ref()
            .is_some_and(|(id, _)| id == account_id)
        {
            self.inspecting_removal = None;
        }
        if matches!(
            &self.restored_focus,
            Some(FocusTarget::RemoveAccountButton(id)) if id == account_id
        ) {
            self.restored_focus = None;
        }
        if self
            .modal
            .as_ref()
            .is_some_and(|modal| modal.targets_account(account_id))
        {
            self.modal = None;
        }

        self.mailbox.floating_menu = None;
        self.mailbox.clear_row_interactions();
        self.mailbox.account_unread_counts.remove(account_id);
        if matches!(&self.mailbox.scope, MailboxScope::Account(id) if id == account_id) {
            self.mailbox.scope = MailboxScope::AllMailboxes;
            self.mailbox.scroll_offset_y = 0.0;
            self.mailbox.page = ThreadListPage::default();
            self.mailbox.page_loaded = false;
        }

        if self.snapshot.accounts.is_empty() {
            self.mailbox.reset_for_empty_accounts();
            self.modal = None;
            self.inspecting_removal = None;
            self.restored_focus = None;
            if self.surface == ActiveSurface::SignIn
                && matches!(self.sign_in.mode, SignInMode::Add { .. })
            {
                // Preserve an in-progress Add Account form when the last existing account vanishes.
                self.sign_in.mode = SignInMode::Add {
                    return_to_preferences: false,
                };
            } else {
                self.reset_sign_in(SignInForm::new());
                self.error_banner = None;
            }
            self.surface = ActiveSurface::SignIn;
        } else if self.surface == ActiveSurface::SignIn
            && matches!(
                &self.sign_in.mode,
                SignInMode::Edit { account_id: edit_id } if edit_id == account_id
            )
        {
            self.reset_sign_in(SignInForm::new());
            self.error_banner = None;
            self.surface = ActiveSurface::Preferences;
        }
    }

    fn reset_sign_in(&mut self, form: SignInForm) {
        self.sign_in_seq = self.sign_in_seq.wrapping_add(1);
        self.sign_in = form;
    }

    fn next_test_seq(&mut self, account_id: &AccountId) -> u64 {
        let entry = self.test_seq.entry(account_id.clone()).or_insert(0);
        *entry = entry.wrapping_add(1);
        *entry
    }

    pub fn title(&self) -> String {
        String::from("m41 mail")
    }

    pub fn theme(&self) -> Theme {
        tokens::light_calm_theme()
    }

    /// Resolves the active account using `app_settings.default_account_id` with fallback to oldest account.
    pub fn active_account(&self) -> Option<&AccountSummary> {
        if let Some(default_id) = &self.snapshot.settings.default_account_id
            && let Some(acct) = self
                .snapshot
                .accounts
                .iter()
                .find(|a| &a.account_id == default_id)
        {
            return Some(acct);
        }
        self.snapshot.accounts.first()
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowResized(size) => {
                self.window_width = size.width;
                if size.height.is_finite() && size.height > 0.0 {
                    self.mailbox.viewport_height = size.height;
                }
                if self.surface == ActiveSurface::MailboxList && self.mailbox.needs_window_fetch() {
                    self.reload_thread_page_task()
                } else {
                    Task::none()
                }
            }
            Message::CloseRequested(window_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.shutting_down = true;
                let core = Arc::clone(&self.core);
                Task::perform(shutdown_core(core), move |res| {
                    Message::ShutdownCompleted(window_id, res)
                })
            }
            Message::ShutdownCompleted(window_id, result) => {
                if let Err(err) = result {
                    tracing::error!(target: "mail_ui::shutdown", "graceful_shutdown_failed={err}");
                }
                window::close(window_id)
            }
            Message::CoreControl(CoreEvent::AccountUpdated(_)) => {
                // RefreshSignal::SnapshotChanged handles UI reloads; AccountUpdated targets sync workers.
                Task::none()
            }
            Message::CoreControl(CoreEvent::AccountRemoved(account_id)) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.apply_account_removed(&account_id);
                let snap_task = self.reload_snapshot_task();
                if self.snapshot.accounts.is_empty() {
                    snap_task
                } else {
                    Task::batch([snap_task, self.reload_mailbox_data_task()])
                }
            }
            Message::CoreControl(CoreEvent::InitialSyncCompleted(account_id)) => {
                if self.shutting_down {
                    return Task::none();
                }
                if let Some(acct) = self
                    .snapshot
                    .accounts
                    .iter_mut()
                    .find(|a| a.account_id == account_id)
                {
                    acct.initial_sync_completed = true;
                }
                Task::batch([
                    self.reload_snapshot_task(),
                    self.reload_mailbox_data_task(),
                ])
            }
            Message::CoreControl(CoreEvent::ThreadMerged { .. })
            | Message::CoreRefresh(RefreshSignal::MailboxUpdated(_)) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.reload_mailbox_data_task()
            }
            Message::CoreControl(CoreEvent::SnapshotReady)
            | Message::CoreRefresh(RefreshSignal::SnapshotChanged) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.reload_snapshot_task()
            }
            Message::CoreRefresh(RefreshSignal::SyncStatusChanged(status)) => {
                if !self.shutting_down {
                    let completed_now = status.initial_sync_completed;
                    let acct_id = status.account_id.clone();
                    self.sync_statuses.insert(acct_id.clone(), status);
                    if completed_now
                        && let Some(acct) = self
                            .snapshot
                            .accounts
                            .iter_mut()
                            .find(|a| a.account_id == acct_id)
                        && !acct.initial_sync_completed
                    {
                        acct.initial_sync_completed = true;
                        return self.reload_mailbox_data_task();
                    }
                }
                Task::none()
            }
            Message::SnapshotLoaded(seq, Ok(snapshot)) => {
                if self.shutting_down || seq < self.snapshot_seq {
                    return Task::none();
                }
                let was_empty = self.snapshot.accounts.is_empty();
                let in_initial_onboarding = self.surface == ActiveSurface::SignIn
                    && matches!(
                        self.sign_in.mode,
                        SignInMode::Add {
                            return_to_preferences: false
                        }
                    );
                let in_sign_in_add = self.surface == ActiveSurface::SignIn
                    && matches!(self.sign_in.mode, SignInMode::Add { .. });
                let editing_missing = match &self.sign_in.mode {
                    SignInMode::Edit { account_id } if self.surface == ActiveSurface::SignIn => {
                        !snapshot.accounts.iter().any(|a| &a.account_id == account_id)
                    }
                    _ => false,
                };

                let should_clear_banner = if snapshot.accounts.is_empty() {
                    !in_sign_in_add
                        || self.error_banner.as_deref() == Some("Storage read failed")
                } else if self.surface == ActiveSurface::SignIn
                    && !in_initial_onboarding
                    && !editing_missing
                {
                    self.error_banner.as_deref() == Some("Storage read failed")
                } else {
                    true
                };

                if snapshot.accounts.is_empty() {
                    if in_sign_in_add {
                        self.sign_in.mode = SignInMode::Add {
                            return_to_preferences: false,
                        };
                    } else {
                        self.reset_sign_in(SignInForm::new());
                    }
                    self.surface = ActiveSurface::SignIn;
                } else if in_initial_onboarding && was_empty {
                    self.reset_sign_in(SignInForm::new());
                    self.surface = ActiveSurface::MailboxList;
                } else if editing_missing {
                    self.reset_sign_in(SignInForm::new());
                    self.surface = ActiveSurface::Preferences;
                }

                let live_ids: HashSet<&AccountId> =
                    snapshot.accounts.iter().map(|a| &a.account_id).collect();
                self.testing_accounts.retain(|id, _| live_ids.contains(id));
                self.test_seq.retain(|id, _| live_ids.contains(id));
                self.account_statuses.retain(|id, _| live_ids.contains(id));
                self.sync_statuses.retain(|id, _| live_ids.contains(id));
                if self
                    .selected_folders_account
                    .as_ref()
                    .is_some_and(|id| !live_ids.contains(id))
                {
                    self.selected_folders_account = None;
                    self.folder_mapping_error = None;
                }
                self.expanded_identities.retain(|id| live_ids.contains(id));
                self.identity_drafts.retain(|id, _| live_ids.contains(id));
                if self
                    .inspecting_removal
                    .as_ref()
                    .is_some_and(|(id, _)| !live_ids.contains(id))
                {
                    self.inspecting_removal = None;
                }
                if matches!(
                    &self.restored_focus,
                    Some(FocusTarget::RemoveAccountButton(id)) if !live_ids.contains(id)
                ) {
                    self.restored_focus = None;
                }
                if let Some(modal) = &self.modal
                    && match &modal.action {
                        ConfirmationAction::RemoveAccount { account_id, .. }
                        | ConfirmationAction::ExpungeFromTrash { account_id, .. } => {
                            !live_ids.contains(account_id)
                        }
                    }
                {
                    self.modal = None;
                }
                let accounts_changed = self.snapshot.accounts.len() != snapshot.accounts.len()
                    || self
                        .snapshot
                        .accounts
                        .iter()
                        .zip(&snapshot.accounts)
                        .any(|(a, b)| a.account_id != b.account_id);
                if accounts_changed
                    && matches!(
                        self.mailbox.floating_menu,
                        Some(mailbox_list::FloatingMenu::AccountPopover { .. })
                    )
                {
                    self.mailbox.floating_menu = None;
                }
                if matches!(
                    &self.mailbox.scope,
                    MailboxScope::Account(id) if !live_ids.contains(id)
                ) {
                    self.mailbox.scope = MailboxScope::AllMailboxes;
                    self.mailbox.floating_menu = None;
                    self.mailbox.scroll_offset_y = 0.0;
                    self.mailbox.page = ThreadListPage::default();
                    self.mailbox.page_loaded = false;
                }
                self.mailbox
                    .account_unread_counts
                    .retain(|id, _| live_ids.contains(id));

                if snapshot.accounts.is_empty() {
                    self.mailbox.reset_for_empty_accounts();
                    self.modal = None;
                    self.inspecting_removal = None;
                    self.restored_focus = None;
                }

                self.snapshot = snapshot;
                if should_clear_banner {
                    self.error_banner = None;
                }
                if self.snapshot.accounts.is_empty() {
                    Task::none()
                } else {
                    self.reload_mailbox_data_task()
                }
            }
            Message::SnapshotLoaded(seq, Err(err)) => {
                if self.shutting_down || seq < self.snapshot_seq {
                    return Task::none();
                }
                tracing::error!(target: "mail_ui::snapshot", "snapshot_reload_failed={err}");
                self.error_banner = Some(String::from("Storage read failed"));
                Task::none()
            }
            Message::SelectPreset(kind) => {
                if !self.sign_in.connecting {
                    self.sign_in.select_preset(kind);
                    self.error_banner = None;
                }
                Task::none()
            }
            Message::EmailChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_email(val);
                }
                Task::none()
            }
            Message::PasswordChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.password = val;
                }
                Task::none()
            }
            Message::DisplayNameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.display_name = val;
                }
                Task::none()
            }
            Message::FromEmailChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.from_email = val;
                }
                Task::none()
            }
            Message::ToggleServers => {
                self.sign_in.servers_expanded = !self.sign_in.servers_expanded;
                Task::none()
            }
            Message::ImapHostChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_host = val;
                }
                Task::none()
            }
            Message::ImapPortChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_port = val;
                }
                Task::none()
            }
            Message::ImapTlsModeSelected(mode) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_tls_mode = mode;
                }
                Task::none()
            }
            Message::ImapUsernameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_imap_username(val);
                }
                Task::none()
            }
            Message::SmtpHostChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_host = val;
                }
                Task::none()
            }
            Message::SmtpPortChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_port = val;
                }
                Task::none()
            }
            Message::SmtpTlsModeSelected(mode) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_tls_mode = mode;
                }
                Task::none()
            }
            Message::SmtpUsernameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_smtp_username(val);
                }
                Task::none()
            }
            Message::ConnectSubmitted => self.handle_connect_submitted(),
            Message::CancelSignIn => self.handle_cancel_sign_in(),
            Message::AddAccountCompleted(seq, result) => {
                self.handle_add_account_completed(seq, result)
            }
            Message::UpdateAccountCompleted(seq, result) => {
                self.handle_update_account_completed(seq, result)
            }
            Message::OpenPreferences => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.mailbox.floating_menu = None;
                self.restored_focus = None;
                if !self.snapshot.accounts.is_empty() {
                    self.surface = ActiveSurface::Preferences;
                }
                Task::none()
            }
            Message::BackToInbox => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                self.inspecting_removal = None;
                if !self.snapshot.accounts.is_empty() {
                    self.surface = ActiveSurface::MailboxList;
                    if !self.mailbox.page_loaded {
                        return self.reload_mailbox_data_task();
                    }
                }
                Task::none()
            }
            Message::OpenAddAccount => self.handle_open_add_account(),
            Message::OpenEditAccount(account_id) => self.handle_open_edit_account(account_id),
            Message::TestAccountConnection(account_id) => {
                self.handle_test_account_connection(account_id)
            }
            Message::TestAccountConnectionCompleted(account_id, seq, result) => {
                self.handle_test_account_connection_completed(account_id, seq, result)
            }
            Message::ToggleIdentities(account_id) => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                if !self.expanded_identities.remove(&account_id) {
                    self.expanded_identities.insert(account_id);
                }
                Task::none()
            }
            Message::IdentityDraftNameChanged(account_id, val) => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                let draft = self.identity_drafts.entry(account_id).or_default();
                if !draft.busy {
                    draft.display_name = val;
                }
                Task::none()
            }
            Message::IdentityDraftEmailChanged(account_id, val) => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                let draft = self.identity_drafts.entry(account_id).or_default();
                if !draft.busy {
                    draft.email_address = val;
                }
                Task::none()
            }
            Message::AddIdentitySubmitted(account_id) => {
                self.handle_add_identity_submitted(account_id)
            }
            Message::SetDefaultIdentity(account_id, identity_id) => {
                self.handle_set_default_identity(account_id, identity_id)
            }
            Message::DeleteIdentity(account_id, identity_id) => {
                self.handle_delete_identity(account_id, identity_id)
            }
            Message::AccountPreferenceUpdated(account_id, clear_draft, result) => {
                self.handle_account_preference_updated(account_id, clear_draft, result)
            }
            Message::RequestRemoveAccount(account_id) => {
                self.handle_request_remove_account(account_id)
            }
            Message::AccountRemovalInspected(account_id, seq, result) => {
                self.handle_account_removal_inspected(account_id, seq, result)
            }
            Message::ModalDismissed => self.handle_modal_dismissed(),
            Message::ModalFocusToggled => {
                if let Some(modal) = self.modal.as_mut()
                    && !modal.busy
                {
                    modal.focused = modal.focused.toggle();
                }
                Task::none()
            }
            Message::ModalActivateFocused => self.handle_modal_activate_focused(),
            Message::ModalConfirmed => self.handle_modal_confirmed(),
            Message::ModalScrollIgnored => Task::none(),
            Message::RemoveAccountCompleted(account_id, result) => {
                self.handle_remove_account_completed(account_id, result)
            }
            Message::ActivateRestoredFocus => self.handle_activate_restored_focus(),
            Message::ClearRestoredFocus => {
                self.restored_focus = None;
                Task::none()
            }
            Message::ManualSyncRequested => {
                if self.shutting_down || self.modal.is_some() {
                    return Task::none();
                }
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        core.manual_sync(None)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    Message::ManualSyncCompleted,
                )
            }
            Message::ManualSyncCompleted(res) => {
                if let Err(err) = res {
                    self.error_banner = Some(err);
                }
                Task::none()
            }
            Message::SelectFoldersAccount(account_id) => {
                if self.modal.is_none() {
                    self.selected_folders_account = Some(account_id);
                    self.folder_mapping_error = None;
                }
                Task::none()
            }
            Message::SetFolderMapping(account_id, standard_folder, remote_folder_name) => {
                self.handle_set_folder_mapping(account_id, standard_folder, remote_folder_name)
            }
            Message::FolderMappingUpdated(account_id, result) => {
                self.handle_folder_mapping_updated(account_id, result)
            }
            Message::SetSyncInterval(account_id, sync_interval) => {
                self.handle_set_sync_interval(account_id, sync_interval)
            }
            Message::SyncIntervalUpdated(account_id, result) => {
                self.handle_sync_interval_updated(account_id, result)
            }
            Message::ToggleFolderDropdown => self.handle_toggle_folder_dropdown(),
            Message::ToggleAccountPopover => self.handle_toggle_account_popover(),
            Message::CloseFloatingMenu => self.handle_close_floating_menu(),
            Message::FloatingMenuMove(delta) => self.handle_floating_menu_move(delta),
            Message::FloatingMenuActivate => self.handle_floating_menu_activate(),
            Message::SelectFolder(folder) => self.handle_select_folder(folder),
            Message::SelectMailboxScope(scope) => self.handle_select_mailbox_scope(scope),
            Message::AccountPopoverAddAccount => self.handle_open_add_account_from_mailbox(),
            Message::MailboxScrolled(viewport) => self.handle_mailbox_scrolled(viewport),
            Message::LogoScrollToTop => self.handle_logo_scroll_to_top(),
            Message::ComposeRequested => self.handle_compose_requested(),
            Message::DismissComposeNotice => {
                self.mailbox.compose_notice = None;
                Task::none()
            }
            Message::ThreadPageLoaded(seq, result) => self.handle_thread_page_loaded(seq, result),
            Message::MailboxCountsLoaded(seq, result) => {
                self.handle_mailbox_counts_loaded(seq, result)
            }
            Message::ThreadRowHovered(thread_id) => self.handle_thread_row_hovered(thread_id),
            Message::ThreadRowHoverExited(thread_id) => {
                self.handle_thread_row_hover_exited(thread_id)
            }
            Message::MailboxFocusRowMove(delta) => self.handle_mailbox_focus_row_move(delta),
            Message::MailboxFocusTriageMove(delta) => self.handle_mailbox_focus_triage_move(delta),
            Message::MailboxActivateFocusedTriage => self.handle_mailbox_activate_focused_triage(),
            Message::MailboxClearRowFocus => self.handle_mailbox_clear_row_focus(),
            Message::ThreadTriageRequested(account_id, thread_id, action) => {
                self.handle_thread_triage_requested(account_id, thread_id, action)
            }
            Message::ThreadTriageCompleted(result) => self.handle_thread_triage_completed(result),
            Message::RequestExpungeFromTrash {
                account_id,
                thread_id,
                subject,
            } => self.handle_request_expunge_from_trash(account_id, thread_id, subject),
            Message::ExpungeFromTrashCompleted(thread_id, result) => {
                self.handle_expunge_from_trash_completed(thread_id, result)
            }
            Message::SearchQueryChanged(query) => self.handle_search_query_changed(query),
            Message::ClearSearchQuery => self.handle_clear_search_query(),
            Message::ToggleUnreadFilter => self.handle_toggle_unread_filter(),
            Message::ToggleStarredFilter => self.handle_toggle_starred_filter(),
            Message::ResetMailboxFilters => self.handle_reset_mailbox_filters(),
        }
    }

    fn reload_snapshot_task(&mut self) -> Task<Message> {
        self.snapshot_seq = self.snapshot_seq.wrapping_add(1);
        let seq = self.snapshot_seq;
        let core = Arc::clone(&self.core);
        Task::perform(
            async move { core.snapshot().await.map_err(|err| err.to_string()) },
            move |res| Message::SnapshotLoaded(seq, res),
        )
    }

    pub fn subscription(&self) -> Subscription<Message> {
        let mut subs = vec![
            window::close_requests().map(Message::CloseRequested),
            window::resize_events().map(|(_id, size)| Message::WindowResized(size)),
            Subscription::run_with(CoreSubKey(Arc::clone(&self.core)), core_event_stream),
        ];

        if self.modal.is_some() {
            subs.push(event::listen_with(map_modal_event));
        } else if self.mailbox.floating_menu.is_some() {
            subs.push(event::listen_with(map_floating_menu_event));
        } else if self.surface == ActiveSurface::MailboxList
            && (!self.mailbox.page.rows.is_empty() || !self.mailbox.search_query.is_empty())
            && matches!(
                self.restored_focus,
                None | Some(FocusTarget::ThreadDeleteButton(_))
            )
        {
            subs.push(event::listen_with(map_mailbox_row_key_event));
        } else if self.restored_focus.is_some() {
            subs.push(event::listen_with(map_restored_focus_event));
        }

        Subscription::batch(subs)
    }

    pub fn view(&self) -> Element<'_, Message> {
        let content = match self.surface {
            ActiveSurface::SignIn => self.view_sign_in(),
            ActiveSurface::MailboxList => self.view_mailbox_list(),
            ActiveSurface::Preferences => self.view_preferences(),
        };

        let base = container(content)
            .width(Fill)
            .height(Fill)
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::CANVAS)),
                text_color: Some(tokens::INK_PRIMARY),
                ..container::Style::default()
            });

        if let Some(modal) = &self.modal {
            stack![base, self.view_modal_overlay(modal)]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            base.into()
        }
    }

    fn view_error_banner(&self) -> Option<Element<'_, Message>> {
        self.error_banner
            .as_deref()
            .map(widgets::view_error_banner)
    }
}

async fn shutdown_core(core: Arc<CoreHandle>) -> Result<(), String> {
    core.shutdown().await.map_err(|err| err.to_string())
}

struct CoreSubKey(Arc<CoreHandle>);

impl PartialEq for CoreSubKey {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for CoreSubKey {}

impl Hash for CoreSubKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

fn core_event_stream(key: &CoreSubKey) -> impl Stream<Item = Message> + use<> {
    let core = Arc::clone(&key.0);
    stream::channel(32, async move |mut output| {
        let mut control_rx = core.take_control_receiver().await;
        let mut refresh_rx = core.subscribe_refresh();

        loop {
            tokio::select! {
                ctrl = async {
                    match control_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending::<Option<CoreEvent>>().await,
                    }
                } => {
                    match ctrl {
                        Some(ev) => {
                            if output.send(Message::CoreControl(ev)).await.is_err() {
                                break;
                            }
                        }
                        None => {
                            control_rx = None;
                        }
                    }
                }
                refresh = refresh_rx.recv() => {
                    match refresh {
                        Ok(sig) => {
                            if output.send(Message::CoreRefresh(sig)).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            if output
                                .send(Message::CoreRefresh(RefreshSignal::SnapshotChanged))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    })
}
