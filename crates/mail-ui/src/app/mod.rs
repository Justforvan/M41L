//! MVU application state, `CoreHandle` event subscriptions, Light Calm surfaces, and shutdown hook.

mod composer;
mod events;
mod mailbox_list;
mod message_view;
mod modal;
mod outbox;
mod preferences;
mod sign_in;
mod widgets;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iced::widget::{container, scrollable, stack, text_editor};
use iced::{Background, Element, Fill, Size, Task, Theme, window};

use mail_core::credentials::SecretString;
use mail_core::domain::{
    AccountId, AccountRemovalInspection, AccountSummary, AccountUnreadCount, AppSnapshot,
    AttachmentId, DraftAttachment, DraftId, DraftListPage, FetchedBodyDetail, FolderCounts,
    LocalDraft, MailboxScope, MessageId, OutboxId, ProviderKind, SaveDraftRequest,
    SenderIdentityId, StandardFolder, SyncInterval, SyncStatus, ThreadDetail, ThreadId,
    ThreadListPage, ThreadTriageAction, TlsMode, TriageOutcome,
};
use mail_core::error::CoreError;
use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};
use mail_render::document::EmailDocumentSession;
use mail_render::links::MailtoTarget;

use self::composer::{ComposerField, ComposerOrigin, ComposerState, composer_save_request};
#[cfg(test)]
use self::events::{CoreSubKey, core_event_stream};
use self::mailbox_list::MailboxListState;
use self::message_view::{
    AttachmentActionError, BodyFetchError, MessageViewState, QuickReplyOrigin,
};
use self::modal::{ConfirmationModal, FocusTarget};
use self::preferences::{AccountRowStatus, IdentityDraft};
use self::sign_in::SignInForm;
use crate::theme::tokens;

/// Top-level single-canvas surfaces in M41L.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSurface {
    SignIn,
    MailboxList,
    MessageView,
    Composer,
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
    message_view: MessageViewState,
    composer: Option<ComposerState>,
    last_mailto_effect: Option<MailtoTarget>,
    #[cfg(test)]
    opened_external_urls: Vec<String>,
    #[cfg(test)]
    fail_next_local_open: bool,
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
    ComposerStaleDiscardFinished,
    ActivateDraft(DraftId),
    ComposerBodyAction(text_editor::Action),
    ComposerFieldChanged(ComposerField, String),
    ComposerIdentitySelected(SenderIdentityId),
    ComposerToggleCc,
    ComposerToggleBcc,
    ComposerFocusMove(isize),
    ComposerActivateFocus,
    ComposerClearFocus,
    ComposerAutoSaveDue(DraftId, u64),
    ComposerDraftCreated(DraftId, Result<mail_core::domain::LocalDraft, String>),
    ComposerDraftLoaded(
        DraftId,
        Result<Option<mail_core::domain::LocalDraft>, String>,
    ),
    ComposerSaved(DraftId, u64, Result<mail_core::domain::LocalDraft, String>),
    ComposerBack,
    ComposerDiscardRequested,
    ComposerDiscarded(DraftId, bool, Result<(), String>),
    ComposerSend,
    ComposerSent(DraftId, Result<(), String>),
    ComposerAttachRequested,
    ComposerAttachmentPicked(DraftId, u64, Option<PathBuf>),
    ComposerAttachmentAdded(DraftId, u64, Result<DraftAttachment, String>),
    ComposerRemoveAttachment(AttachmentId),
    ComposerAttachmentRemoved(DraftId, u64, AttachmentId, Result<(), String>),
    RetryOutboxRequested(OutboxId),
    RetryOutboxCompleted(OutboxId, Result<(), String>),
    EditOutboxRequested(OutboxId),
    EditOutboxCompleted(OutboxId, Result<LocalDraft, String>),
    DiscardOutboxRequested(OutboxId),
    DiscardOutboxCompleted(OutboxId, Result<(), String>),
    DraftPageLoaded(u64, Result<DraftListPage, String>),
    DiscardDraftRequested(DraftId),
    DraftDiscarded(DraftId, Result<(), String>),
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
    OpenThread {
        account_id: AccountId,
        thread_id: ThreadId,
    },
    BackFromMessageView,
    ThreadDetailLoaded(u64, Result<Option<ThreadDetail>, String>),
    QuickReplyBodyAction(text_editor::Action),
    QuickReplyAutoSaveDue(DraftId, u64),
    QuickReplyDraftCreated(u64, DraftId, Result<LocalDraft, String>),
    QuickReplyDraftLoaded(u64, DraftId, Result<Option<LocalDraft>, String>),
    QuickReplySaved(DraftId, u64, Result<LocalDraft, String>),
    QuickReplySend,
    QuickReplySent(DraftId, Result<(), String>),
    QuickReplyExpand,
    QuickReplyExpanded(DraftId, Result<LocalDraft, String>),
    QuickReplyOrphanPromoted(DraftId, Result<LocalDraft, String>),
    QuickReplyDiscarded(DraftId, Result<(), String>),
    QuickReplyStaleDiscardFinished,
    QuickReplyFocusMove(isize),
    QuickReplyActivateFocus,
    QuickReplyClearFocus,
    FetchMessageBody {
        account_id: AccountId,
        message_id: MessageId,
    },
    BodyFetched(u64, MessageId, Result<FetchedBodyDetail, BodyFetchError>),
    ReadingViewTriageRequested(ThreadTriageAction),
    ReadingViewTriageCompleted(Result<TriageOutcome, String>),
    ReplyFromMessageView,
    ReplyAllFromMessageView,
    ForwardFromMessageView,
    HtmlSessionPrepared(u64, MessageId, Result<EmailDocumentSession, &'static str>),
    OpenHyperlink(String),
    LoadRemoteImages(MessageId),
    RemoteImagesLoaded(u64, MessageId, Result<HashMap<String, Vec<u8>>, String>),
    TogglePlainTextMode,
    OpenInBrowser,
    BrowserFallbackExported(u64, Result<PathBuf, String>),
    DismissBrowserFallbackNotice,
    OpenAttachment {
        account_id: AccountId,
        message_id: MessageId,
        attachment_id: AttachmentId,
    },
    AttachmentOpened(u64, AttachmentId, Result<PathBuf, AttachmentActionError>),
    SaveAttachmentRequested {
        account_id: AccountId,
        message_id: MessageId,
        attachment_id: AttachmentId,
        sanitized_name: String,
    },
    SaveAttachmentDestinationChosen {
        seq: u64,
        account_id: AccountId,
        message_id: MessageId,
        attachment_id: AttachmentId,
        destination: Option<PathBuf>,
    },
    AttachmentSaved(u64, AttachmentId, Result<(), AttachmentActionError>),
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
            message_view: MessageViewState::new(),
            composer: None,
            last_mailto_effect: None,
            #[cfg(test)]
            opened_external_urls: Vec::new(),
            #[cfg(test)]
            fail_next_local_open: false,
        };
        let init_task = if state.surface == ActiveSurface::MailboxList {
            state.reload_mailbox_data_task()
        } else {
            Task::none()
        };
        (state, init_task)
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
                if self.surface == ActiveSurface::MailboxList {
                    if self.mailbox.folder == StandardFolder::Drafts
                        && self.mailbox.needs_draft_window_fetch()
                    {
                        return self.reload_draft_page_task();
                    }
                    if self.mailbox.folder != StandardFolder::Drafts
                        && self.mailbox.needs_window_fetch()
                    {
                        return self.reload_thread_page_task();
                    }
                }
                Task::none()
            }
            Message::CloseRequested(window_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.shutting_down = true;
                let (composer_plan, quick_reply_plan) = self.editor_close_plans();
                let core = Arc::clone(&self.core);
                Task::perform(
                    flush_editors_and_shutdown(core, composer_plan, quick_reply_plan),
                    move |res| Message::ShutdownCompleted(window_id, res),
                )
            }
            Message::ShutdownCompleted(window_id, result) => {
                if let Err(err) = result {
                    tracing::error!(target: "mail_ui::shutdown", "graceful_shutdown_failed={err}");
                }
                window::close(window_id)
            }
            Message::CoreControl(event) => self.handle_core_event(event),
            Message::CoreRefresh(signal) => self.handle_core_refresh(signal),
            Message::SnapshotLoaded(seq, result) => self.handle_snapshot_loaded(seq, result),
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
            Message::ComposerStaleDiscardFinished => Task::none(),
            Message::ActivateDraft(draft_id) => self.handle_activate_draft_row(draft_id),
            Message::ComposerBodyAction(action) => self.handle_composer_body_action(action),
            Message::ComposerFieldChanged(field, value) => {
                self.handle_composer_field_changed(field, value)
            }
            Message::ComposerIdentitySelected(identity_id) => {
                self.handle_composer_identity_selected(identity_id)
            }
            Message::ComposerToggleCc => self.handle_composer_toggle_cc(),
            Message::ComposerToggleBcc => self.handle_composer_toggle_bcc(),
            Message::ComposerFocusMove(delta) => self.handle_composer_focus_move(delta),
            Message::ComposerActivateFocus => self.handle_composer_activate_focus(),
            Message::ComposerClearFocus => self.handle_composer_clear_focus(),
            Message::ComposerAutoSaveDue(draft_id, seq) => {
                self.handle_composer_auto_save_due(draft_id, seq)
            }
            Message::ComposerDraftCreated(draft_id, result) => {
                self.handle_composer_draft_created(draft_id, result)
            }
            Message::ComposerDraftLoaded(draft_id, result) => {
                self.handle_composer_draft_loaded(draft_id, result)
            }
            Message::ComposerSaved(draft_id, seq, result) => {
                self.handle_composer_saved(draft_id, seq, result)
            }
            Message::ComposerBack => self.handle_composer_back(),
            Message::ComposerDiscardRequested => self.handle_composer_discard(),
            Message::ComposerDiscarded(draft_id, exit, result) => {
                self.handle_composer_discarded(draft_id, exit, result)
            }
            Message::ComposerSend => self.handle_composer_send(),
            Message::ComposerSent(draft_id, result) => self.handle_composer_sent(draft_id, result),
            Message::ComposerAttachRequested => self.handle_composer_attach_requested(),
            Message::ComposerAttachmentPicked(draft_id, seq, path) => {
                self.handle_composer_attachment_picked(draft_id, seq, path)
            }
            Message::ComposerAttachmentAdded(draft_id, seq, result) => {
                self.handle_composer_attachment_added(draft_id, seq, result)
            }
            Message::ComposerRemoveAttachment(attachment_id) => {
                self.handle_composer_remove_attachment(attachment_id)
            }
            Message::ComposerAttachmentRemoved(draft_id, seq, attachment_id, result) => {
                self.handle_composer_attachment_removed(draft_id, seq, attachment_id, result)
            }
            Message::RetryOutboxRequested(outbox_id) => {
                self.handle_retry_outbox_requested(outbox_id)
            }
            Message::RetryOutboxCompleted(outbox_id, result) => {
                self.handle_retry_outbox_completed(outbox_id, result)
            }
            Message::EditOutboxRequested(outbox_id) => self.handle_edit_outbox_requested(outbox_id),
            Message::EditOutboxCompleted(outbox_id, result) => {
                self.handle_edit_outbox_completed(outbox_id, result)
            }
            Message::DiscardOutboxRequested(outbox_id) => {
                self.handle_discard_outbox_requested(outbox_id)
            }
            Message::DiscardOutboxCompleted(outbox_id, result) => {
                self.handle_discard_outbox_completed(outbox_id, result)
            }
            Message::DraftPageLoaded(seq, result) => self.handle_draft_page_loaded(seq, result),
            Message::DiscardDraftRequested(draft_id) => {
                self.handle_discard_draft_requested(draft_id)
            }
            Message::DraftDiscarded(draft_id, result) => {
                self.handle_draft_discarded(draft_id, result)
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
            Message::OpenThread {
                account_id,
                thread_id,
            } => self.handle_open_thread(account_id, thread_id),
            Message::BackFromMessageView => self.handle_back_from_message_view(),
            Message::ThreadDetailLoaded(seq, result) => {
                self.handle_thread_detail_loaded(seq, result)
            }
            Message::QuickReplyBodyAction(action) => self.handle_quick_reply_body_action(action),
            Message::QuickReplyAutoSaveDue(draft_id, seq) => {
                self.handle_quick_reply_auto_save_due(draft_id, seq)
            }
            Message::QuickReplyDraftCreated(seq, minted_id, result) => {
                self.handle_quick_reply_draft_created(seq, minted_id, result)
            }
            Message::QuickReplyStaleDiscardFinished => Task::none(),
            Message::QuickReplyDraftLoaded(seq, draft_id, result) => {
                self.handle_quick_reply_draft_loaded(seq, draft_id, result)
            }
            Message::QuickReplySaved(draft_id, seq, result) => {
                self.handle_quick_reply_saved(draft_id, seq, result)
            }
            Message::QuickReplySend => self.handle_quick_reply_send(),
            Message::QuickReplySent(draft_id, result) => {
                self.handle_quick_reply_sent(draft_id, result)
            }
            Message::QuickReplyExpand => self.handle_quick_reply_expand(),
            Message::QuickReplyExpanded(draft_id, result) => {
                self.handle_quick_reply_expanded(draft_id, result)
            }
            Message::QuickReplyOrphanPromoted(draft_id, result) => {
                self.handle_quick_reply_orphan_promoted(draft_id, result)
            }
            Message::QuickReplyDiscarded(draft_id, result) => {
                self.handle_quick_reply_discarded(draft_id, result)
            }
            Message::QuickReplyFocusMove(delta) => self.handle_quick_reply_focus_move(delta),
            Message::QuickReplyActivateFocus => self.handle_quick_reply_activate_focus(),
            Message::QuickReplyClearFocus => self.handle_quick_reply_clear_focus(),
            Message::FetchMessageBody {
                account_id,
                message_id,
            } => self.handle_fetch_message_body(account_id, message_id),
            Message::BodyFetched(seq, message_id, result) => {
                self.handle_message_body_fetched(seq, message_id, result)
            }
            Message::ReadingViewTriageRequested(action) => {
                self.handle_message_view_triage_requested(action)
            }
            Message::ReadingViewTriageCompleted(result) => {
                self.handle_message_view_triage_completed(result)
            }
            Message::ReplyFromMessageView => self.handle_reply_from_message_view(false),
            Message::ReplyAllFromMessageView => self.handle_reply_from_message_view(true),
            Message::ForwardFromMessageView => self.handle_forward_from_message_view(),
            Message::HtmlSessionPrepared(seq, message_id, result) => {
                self.handle_html_session_prepared(seq, message_id, result)
            }
            Message::OpenHyperlink(raw_url) => self.handle_open_hyperlink(raw_url),
            Message::LoadRemoteImages(message_id) => self.handle_load_remote_images(message_id),
            Message::RemoteImagesLoaded(seq, message_id, result) => {
                self.handle_remote_images_loaded(seq, message_id, result)
            }
            Message::TogglePlainTextMode => self.handle_toggle_plain_text_mode(),
            Message::OpenInBrowser => self.handle_open_in_browser(),
            Message::BrowserFallbackExported(seq, result) => {
                self.handle_browser_fallback_exported(seq, result)
            }
            Message::DismissBrowserFallbackNotice => self.handle_dismiss_browser_fallback_notice(),
            Message::OpenAttachment {
                account_id,
                message_id,
                attachment_id,
            } => self.handle_open_attachment(account_id, message_id, attachment_id),
            Message::AttachmentOpened(seq, attachment_id, result) => {
                self.handle_attachment_opened(seq, attachment_id, result)
            }
            Message::SaveAttachmentRequested {
                account_id,
                message_id,
                attachment_id,
                sanitized_name,
            } => self.handle_save_attachment_requested(
                account_id,
                message_id,
                attachment_id,
                sanitized_name,
            ),
            Message::SaveAttachmentDestinationChosen {
                seq,
                account_id,
                message_id,
                attachment_id,
                destination,
            } => self.handle_save_attachment_destination_chosen(
                seq,
                account_id,
                message_id,
                attachment_id,
                destination,
            ),
            Message::AttachmentSaved(seq, attachment_id, result) => {
                self.handle_attachment_saved(seq, attachment_id, result)
            }
        }
    }

    pub(in crate::app) fn open_external_url(&mut self, url: &str) {
        #[cfg(test)]
        {
            let _ = default_open_external_url;
            self.opened_external_urls.push(url.to_owned());
        }
        #[cfg(not(test))]
        {
            default_open_external_url(url);
        }
    }

    pub(in crate::app) fn open_local_path(&mut self, path: &Path) -> bool {
        #[cfg(test)]
        {
            let _ = default_open_local_path;
            if self.fail_next_local_open {
                self.fail_next_local_open = false;
                return false;
            }
            self.opened_external_urls
                .push(path.to_string_lossy().into_owned());
            true
        }
        #[cfg(not(test))]
        {
            default_open_local_path(path)
        }
    }

    pub fn view(&self) -> Element<'_, Message> {
        let content = match self.surface {
            ActiveSurface::SignIn => self.view_sign_in(),
            ActiveSurface::MailboxList => self.view_mailbox_list(),
            ActiveSurface::MessageView => self.view_message_view(),
            ActiveSurface::Composer => self.view_composer(),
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
        self.error_banner.as_deref().map(widgets::view_error_banner)
    }
}

enum ComposerClosePlan {
    None,
    Discard(DraftId),
    Save(SaveDraftRequest),
}

impl AppState {
    fn editor_close_plans(&self) -> (ComposerClosePlan, ComposerClosePlan) {
        (self.composer_close_plan(), self.quick_reply_close_plan())
    }

    fn composer_close_plan(&self) -> ComposerClosePlan {
        let Some(composer) = self.composer.as_ref() else {
            return ComposerClosePlan::None;
        };
        if composer.sending {
            return ComposerClosePlan::None;
        }
        if composer.origin == ComposerOrigin::New && !composer.user_edited {
            return ComposerClosePlan::Discard(composer.draft_id.clone());
        }
        if !composer.dirty {
            return ComposerClosePlan::None;
        }
        match composer_save_request(composer) {
            Some(request) => ComposerClosePlan::Save(request),
            None => ComposerClosePlan::None,
        }
    }

    fn quick_reply_close_plan(&self) -> ComposerClosePlan {
        let quick = &self.message_view.quick_reply;
        if quick.sending {
            return ComposerClosePlan::None;
        }
        if quick.preparing && !quick.user_edited {
            // A find-or-create may land just after this plan; discard it with the close retry.
            if let Some(draft_id) = quick
                .draft_id()
                .or(quick.pending_draft_id.as_ref())
                .cloned()
            {
                return ComposerClosePlan::Discard(draft_id);
            }
            return ComposerClosePlan::None;
        }
        let Some(draft) = quick.draft.as_ref() else {
            return ComposerClosePlan::None;
        };
        if quick.origin == QuickReplyOrigin::New && !quick.user_edited {
            return ComposerClosePlan::Discard(draft.draft_id.clone());
        }
        if !quick.dirty {
            return ComposerClosePlan::None;
        }
        match crate::app::message_view::quick_reply_save_request(quick) {
            Some(request) => ComposerClosePlan::Save(request),
            None => ComposerClosePlan::None,
        }
    }
}

async fn apply_editor_close_plan(core: &CoreHandle, plan: ComposerClosePlan, editor: &'static str) {
    match plan {
        ComposerClosePlan::Discard(draft_id) => {
            if let Err(err) = core.discard_draft(&draft_id).await {
                tracing::warn!(
                    target: "mail_ui::editor",
                    editor,
                    "close_discard_failed={err}"
                );
            }
            // Let an in-flight create finish, then sweep once more before the store closes.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if let Err(err) = core.discard_draft(&draft_id).await {
                tracing::warn!(
                    target: "mail_ui::editor",
                    editor,
                    "close_discard_retry_failed={err}"
                );
            }
        }
        ComposerClosePlan::Save(request) => {
            if let Err(err) = core.save_draft(request.clone()).await {
                tracing::warn!(
                    target: "mail_ui::editor",
                    editor,
                    "close_flush_failed={err}"
                );
                // An in-flight create may insert the row just after the first save attempt.
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                if let Err(retry_err) = core.save_draft(request).await {
                    tracing::warn!(
                        target: "mail_ui::editor",
                        editor,
                        "close_flush_retry_failed={retry_err}"
                    );
                }
            }
        }
        ComposerClosePlan::None => {}
    }
}

async fn flush_editors_and_shutdown(
    core: Arc<CoreHandle>,
    composer_plan: ComposerClosePlan,
    quick_reply_plan: ComposerClosePlan,
) -> Result<(), String> {
    apply_editor_close_plan(&core, composer_plan, "composer").await;
    apply_editor_close_plan(&core, quick_reply_plan, "quick_reply").await;
    core.shutdown().await.map_err(|err| err.to_string())
}

fn default_open_external_url(url: &str) {
    if open::that_detached(url).is_err() {
        tracing::warn!(target: "mail_ui::links", "external_url_open_failed");
    }
}

fn default_open_local_path(path: &Path) -> bool {
    if open::that_detached(path).is_err() {
        tracing::warn!(target: "mail_ui::os_open", "local_path_open_failed");
        false
    } else {
        true
    }
}
