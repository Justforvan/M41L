//! MVU application state, `CoreHandle` event subscriptions, Light Calm surfaces, and shutdown hook.

mod composer;
mod events;
mod mailbox_list;
mod message_view;
mod modal;
mod outbox;
mod preferences;
mod sign_in;
mod update;
mod view;
mod widgets;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use iced::widget::{scrollable, text_editor};
use iced::{Size, Task, Theme, window};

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
