//! Surface-level keyboard focus: ordered stops, Tab/Shift+Tab traversal, Enter/Space activation.
//!
//! Stops are rebuilt from current state on every key event so a stale list can never strand
//! focus. Text stops carry a widget `Id` and are focused with `operation::focus`; they are
//! skipped by Enter/Space so Iced keeps inserting text while an IME composition is active.

use iced::event::{self, Event};
use iced::keyboard;
use iced::mouse;
use iced::widget::{Id, operation};
use iced::{Task, window};
use mail_core::domain::{
    AccountId, AttachmentId, DraftId, MessageId, ProviderKind, SenderIdentityId, StandardFolder,
    SyncInterval, ThreadId, TlsMode,
};
use mail_core::presets::ALL_PROVIDERS;
use mail_render::attachments::{AttachmentSafety, classify_attachment, sanitize_attachment_filename};

use super::mailbox_list::{MailboxListState, RowTriageControl, triage_controls_for_folder};
use super::modal::FocusTarget;
use super::{ActiveSurface, AppState, Message};

/// Widget ids for the Sign In text stops (`Id::new` only accepts `&'static str`).
pub(crate) const SIGN_IN_EMAIL_ID: &str = "m41l-sign-in-email";
pub(crate) const SIGN_IN_PASSWORD_ID: &str = "m41l-sign-in-password";
pub(crate) const SIGN_IN_NAME_ID: &str = "m41l-sign-in-name";
pub(crate) const SIGN_IN_FROM_ID: &str = "m41l-sign-in-from";
pub(crate) const SIGN_IN_IMAP_HOST_ID: &str = "m41l-sign-in-imap-host";
pub(crate) const SIGN_IN_IMAP_PORT_ID: &str = "m41l-sign-in-imap-port";
pub(crate) const SIGN_IN_IMAP_USER_ID: &str = "m41l-sign-in-imap-user";
pub(crate) const SIGN_IN_SMTP_HOST_ID: &str = "m41l-sign-in-smtp-host";
pub(crate) const SIGN_IN_SMTP_PORT_ID: &str = "m41l-sign-in-smtp-port";
pub(crate) const SIGN_IN_SMTP_USER_ID: &str = "m41l-sign-in-smtp-user";
pub(crate) const MAILBOX_SEARCH_ID: &str = "m41l-mailbox-search";
const SURFACE_BLUR_ID: &str = "m41l-surface-blur";

/// One visual-order keyboard stop on the Sign In / Edit Account form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInFocus {
    Back,
    Preset(ProviderKind),
    Email,
    Password,
    DisplayName,
    FromEmail,
    ServersToggle,
    ImapHost,
    ImapPort,
    ImapTls(TlsMode),
    ImapUsername,
    SmtpHost,
    SmtpPort,
    SmtpTls(TlsMode),
    SmtpUsername,
    Cancel,
    Connect,
}

/// One visual-order keyboard stop on the Mailbox List surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MailboxFocus {
    Logo,
    Folder,
    Sync,
    /// Quiet Sync CTA owned by the All Clear empty state (distinct ring from header Sync).
    EmptySync,
    Preferences,
    Account,
    Compose,
    Search,
    SearchClear,
    UnreadFilter,
    StarredFilter,
    Reset,
    PrevPage,
    NextPage,
    Page(u64),
    Row(ThreadId),
    RowTriage(ThreadId, RowTriageControl),
    DraftRow(DraftId),
    DraftDiscard(DraftId),
}

/// One visual-order keyboard stop on the Message View surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageViewFocus {
    Back,
    Reply,
    ReplyAll,
    Forward,
    Triage(RowTriageControl),
    PlainText,
    OpenBrowser,
    LoadImages(MessageId),
    AttachmentSave(MessageId, AttachmentId),
    AttachmentOpen(MessageId, AttachmentId),
}

/// One visual-order keyboard stop on the Mailbox Preferences surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreferencesFocus {
    Back,
    AddAccount,
    Test(AccountId),
    Edit(AccountId),
    Identities(AccountId),
    Remove(AccountId),
    SetDefault(AccountId, SenderIdentityId),
    DeleteIdentity(AccountId, SenderIdentityId),
    IdentityName(AccountId),
    IdentityEmail(AccountId),
    AddIdentity(AccountId),
    FolderPicker(StandardFolder),
    /// Folders account selector shown only with 2+ accounts (inert pick list).
    FoldersAccount,
    SyncInterval(AccountId, SyncInterval),
    GlobalNotifications,
    AccountNotifications(AccountId),
}

/// Surface tag so one stored stop compares across surface switches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SurfaceFocus {
    SignIn(SignInFocus),
    Mailbox(MailboxFocus),
    MessageView(MessageViewFocus),
    Preferences(PreferencesFocus),
}

/// A rebuilt focus stop: its identity, activation message, and optional text widget id.
pub(crate) struct FocusStop {
    pub target: SurfaceFocus,
    pub activate: Option<Message>,
    pub text_id: Option<Id>,
}

fn stop(target: SurfaceFocus, activate: Message) -> FocusStop {
    FocusStop {
        target,
        activate: Some(activate),
        text_id: None,
    }
}

fn text(target: SurfaceFocus, id: &'static str) -> FocusStop {
    FocusStop {
        target,
        activate: None,
        text_id: Some(Id::new(id)),
    }
}

/// A focusable pick list cannot be opened by keyboard in Iced 0.14; it renders a ring only.
fn inert(target: SurfaceFocus) -> FocusStop {
    FocusStop {
        target,
        activate: None,
        text_id: None,
    }
}

impl AppState {
    /// Returns `true` when the keyboard stop currently equals `target`.
    pub(crate) fn is_surface_focus(&self, target: &SurfaceFocus) -> bool {
        self.surface_focus.as_ref() == Some(target)
    }

    /// Ordered focusable stops for the active surface, skipping disabled controls.
    pub(crate) fn surface_focus_stops(&self) -> Vec<FocusStop> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Vec::new();
        }
        match self.surface {
            ActiveSurface::SignIn => self.sign_in_focus_stops(),
            ActiveSurface::MailboxList => self.mailbox_focus_stops(),
            ActiveSurface::MessageView => self.message_view_focus_stops(),
            ActiveSurface::Preferences => self.preferences_focus_stops(),
            ActiveSurface::Composer => Vec::new(),
        }
    }

    fn sign_in_focus_stops(&self) -> Vec<FocusStop> {
        if self.sign_in.connecting {
            return Vec::new();
        }
        let has_accounts = !self.snapshot.accounts.is_empty();
        let mut stops = Vec::new();
        if has_accounts {
            stops.push(stop(SurfaceFocus::SignIn(SignInFocus::Back), Message::CancelSignIn));
        }
        for kind in ALL_PROVIDERS {
            stops.push(stop(
                SurfaceFocus::SignIn(SignInFocus::Preset(kind)),
                Message::SelectPreset(kind),
            ));
        }
        stops.push(text(
            SurfaceFocus::SignIn(SignInFocus::Email),
            SIGN_IN_EMAIL_ID,
        ));
        stops.push(text(
            SurfaceFocus::SignIn(SignInFocus::Password),
            SIGN_IN_PASSWORD_ID,
        ));
        stops.push(text(
            SurfaceFocus::SignIn(SignInFocus::DisplayName),
            SIGN_IN_NAME_ID,
        ));
        if !self.sign_in.is_edit() {
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::FromEmail),
                SIGN_IN_FROM_ID,
            ));
        }
        stops.push(stop(
            SurfaceFocus::SignIn(SignInFocus::ServersToggle),
            Message::ToggleServers,
        ));
        if self.sign_in.servers_expanded {
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::ImapHost),
                SIGN_IN_IMAP_HOST_ID,
            ));
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::ImapPort),
                SIGN_IN_IMAP_PORT_ID,
            ));
            for mode in [TlsMode::ImplicitTls, TlsMode::RequiredStartTls] {
                stops.push(stop(
                    SurfaceFocus::SignIn(SignInFocus::ImapTls(mode)),
                    Message::ImapTlsModeSelected(mode),
                ));
            }
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::ImapUsername),
                SIGN_IN_IMAP_USER_ID,
            ));
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::SmtpHost),
                SIGN_IN_SMTP_HOST_ID,
            ));
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::SmtpPort),
                SIGN_IN_SMTP_PORT_ID,
            ));
            for mode in [TlsMode::ImplicitTls, TlsMode::RequiredStartTls] {
                stops.push(stop(
                    SurfaceFocus::SignIn(SignInFocus::SmtpTls(mode)),
                    Message::SmtpTlsModeSelected(mode),
                ));
            }
            stops.push(text(
                SurfaceFocus::SignIn(SignInFocus::SmtpUsername),
                SIGN_IN_SMTP_USER_ID,
            ));
        }
        if has_accounts {
            stops.push(stop(
                SurfaceFocus::SignIn(SignInFocus::Cancel),
                Message::CancelSignIn,
            ));
        }
        stops.push(stop(
            SurfaceFocus::SignIn(SignInFocus::Connect),
            Message::ConnectSubmitted,
        ));
        stops
    }

    fn mailbox_focus_stops(&self) -> Vec<FocusStop> {
        let mut stops = Vec::new();
        stops.push(stop(SurfaceFocus::Mailbox(MailboxFocus::Logo), Message::LogoScrollToTop));
        stops.push(stop(
            SurfaceFocus::Mailbox(MailboxFocus::Folder),
            Message::ToggleFolderDropdown,
        ));
        let syncing = self.is_active_scope_syncing();
        if !syncing {
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::Sync),
                Message::ManualSyncRequested,
            ));
        }
        stops.push(stop(
            SurfaceFocus::Mailbox(MailboxFocus::Preferences),
            Message::OpenPreferences,
        ));
        stops.push(stop(
            SurfaceFocus::Mailbox(MailboxFocus::Account),
            Message::ToggleAccountPopover,
        ));
        let all_clear = self.is_all_clear_visible();
        if !all_clear {
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::Compose),
                Message::ComposeRequested,
            ));
        }

        if self.mailbox.folder != StandardFolder::Drafts {
            stops.push(text(
                SurfaceFocus::Mailbox(MailboxFocus::Search),
                MAILBOX_SEARCH_ID,
            ));
            if !self.mailbox.search_query.is_empty() {
                stops.push(stop(
                    SurfaceFocus::Mailbox(MailboxFocus::SearchClear),
                    Message::ClearSearchQuery,
                ));
            }
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::UnreadFilter),
                Message::ToggleUnreadFilter,
            ));
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::StarredFilter),
                Message::ToggleStarredFilter,
            ));
        }
        if self.mailbox_stream_skeleton_active() {
            // The stream renders skeleton rows, so Reset, rows, and pagination are not built.
            return stops;
        }
        if all_clear {
            // The empty state owns the only Compose CTA while All Clear is visible.
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::Compose),
                Message::ComposeRequested,
            ));
            if !syncing {
                stops.push(stop(
                    SurfaceFocus::Mailbox(MailboxFocus::EmptySync),
                    Message::ManualSyncRequested,
                ));
            }
        }

        if self.mailbox.active_total_count() == 0 {
            if self.mailbox.folder != StandardFolder::Drafts
                && self.mailbox.has_active_filters()
            {
                stops.push(stop(
                    SurfaceFocus::Mailbox(MailboxFocus::Reset),
                    Message::ResetMailboxFilters,
                ));
            }
            return stops;
        }

        if self.mailbox.folder == StandardFolder::Drafts {
            for row in &self.mailbox.draft_page.rows {
                stops.push(stop(
                    SurfaceFocus::Mailbox(MailboxFocus::DraftRow(row.draft_id.clone())),
                    Message::ActivateDraft(row.draft_id.clone()),
                ));
                stops.push(stop(
                    SurfaceFocus::Mailbox(MailboxFocus::DraftDiscard(row.draft_id.clone())),
                    Message::DiscardDraftRequested(row.draft_id.clone()),
                ));
            }
        } else {
            for row in &self.mailbox.page.rows {
                stops.push(stop(
                    SurfaceFocus::Mailbox(MailboxFocus::Row(row.thread_id.clone())),
                    Message::OpenThread {
                        account_id: row.account_id.clone(),
                        thread_id: row.thread_id.clone(),
                    },
                ));
                for &control in triage_controls_for_folder(self.mailbox.folder) {
                    stops.push(stop(
                        SurfaceFocus::Mailbox(MailboxFocus::RowTriage(
                            row.thread_id.clone(),
                            control,
                        )),
                        Message::MailboxActivateFocusedTriage,
                    ));
                }
            }
        }

        let total_pages = MailboxListState::total_pages_for(self.mailbox.active_total_count()).max(1);
        let current = self.mailbox.current_page.min(total_pages - 1);
        if current > 0 {
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::PrevPage),
                Message::MailboxPrevPage,
            ));
        }
        if self.window_width >= 760.0 {
            for item in super::mailbox_list::visible_page_items(current, total_pages) {
                if let super::mailbox_list::PageNavItem::Page(page) = item
                    && page != current
                {
                    stops.push(stop(
                        SurfaceFocus::Mailbox(MailboxFocus::Page(page)),
                        Message::MailboxGoToPage(page),
                    ));
                }
            }
        }
        if current + 1 < total_pages {
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::NextPage),
                Message::MailboxNextPage,
            ));
        }
        stops
    }

    fn message_view_focus_stops(&self) -> Vec<FocusStop> {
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
        let has_reply_source = super::message_view::has_received_source(detail);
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
                    super::message_view::MessageHtmlState::Ready(prepared) => {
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
                    SurfaceFocus::MessageView(MessageViewFocus::LoadImages(
                        msg.message_id.clone(),
                    )),
                    Message::LoadRemoteImages(msg.message_id.clone()),
                ));
            }
            for attachment in &msg.attachments {
                if matches!(
                    self.message_view.attachment_states.get(&attachment.attachment_id),
                    Some(super::message_view::AttachmentActionState::Busy)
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
        stops
    }

    fn preferences_focus_stops(&self) -> Vec<FocusStop> {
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
                stops.push(inert(SurfaceFocus::Preferences(
                    PreferencesFocus::FoldersAccount,
                )));
            }
            for folder in [
                StandardFolder::Sent,
                StandardFolder::Archive,
                StandardFolder::Trash,
                StandardFolder::Junk,
            ] {
                stops.push(inert(SurfaceFocus::Preferences(
                    PreferencesFocus::FolderPicker(folder),
                )));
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

    pub(crate) fn handle_surface_focus_move(&mut self, delta: isize) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        let stops = self.surface_focus_stops();
        if stops.is_empty() {
            self.surface_focus = None;
            return Task::none();
        }
        let len = stops.len() as isize;
        let current = self
            .surface_focus
            .as_ref()
            .and_then(|focus| stops.iter().position(|stop| &stop.target == focus));
        let index = match current {
            Some(index) => ((index as isize) + delta).rem_euclid(len) as usize,
            None => match self.restored_focus_stop_index(&stops) {
                Some(index) => ((index as isize) + delta).rem_euclid(len) as usize,
                None if delta >= 0 => 0,
                None => (len - 1) as usize,
            },
        };

        let target = stops[index].target.clone();
        let text_id = stops[index].text_id.clone();
        self.surface_focus = Some(target.clone());
        self.restored_focus = None;
        self.mirror_row_focus(&target);
        match text_id {
            Some(id) => operation::focus(id),
            None => operation::focus(Id::new(SURFACE_BLUR_ID)),
        }
    }

    pub(crate) fn handle_surface_activate_focus(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        self.surface_focus = None;
        if self.restored_focus.is_some() {
            return Task::done(Message::ActivateRestoredFocus);
        }
        Task::none()
    }

    pub(crate) fn handle_surface_clear_focus(&mut self) -> Task<Message> {
        self.surface_focus = None;
        self.mailbox.focused_thread_row = None;
        self.mailbox.focused_triage_control = None;
        self.mailbox.focused_draft_row = None;
        self.mailbox.focused_draft_discard = false;
        if self.restored_focus.is_some() {
            return Task::done(Message::ClearRestoredFocus);
        }
        Task::none()
    }

    /// Layered Esc: modal, then floating menu, then active search before any focus cleanup.
    pub(crate) fn handle_surface_escape(&mut self) -> Task<Message> {
        if self.modal.is_some() {
            return self.handle_modal_dismissed();
        }
        if self.mailbox.floating_menu.is_some() {
            return self.handle_close_floating_menu();
        }
        self.surface_focus = None;
        if self.surface == ActiveSurface::MailboxList && self.mailbox.has_active_search() {
            return self.handle_clear_search_query();
        }
        if self.surface == ActiveSurface::MailboxList {
            return Task::done(Message::MailboxClearRowFocus);
        }
        self.restored_focus = None;
        Task::none()
    }

    /// Rebuilds the stop list and returns the activation message for the focused stop.
    ///
    /// This runs inside `update` so activation is literally the same `Message` as a click.
    pub(crate) fn activate_surface_stop(&mut self) -> Task<Message> {
        let stops = self.surface_focus_stops();
        let Some(current) = self.surface_focus.clone() else {
            return self.handle_surface_activate_focus();
        };
        let Some(stop) = stops.into_iter().find(|stop| stop.target == current) else {
            self.surface_focus = None;
            return self.handle_surface_activate_focus();
        };
        match stop.activate {
            Some(message) => self.update(message),
            None => Task::none(),
        }
    }

    fn restored_focus_stop_index(&self, stops: &[FocusStop]) -> Option<usize> {
        let target = match self.restored_focus.as_ref()? {
            FocusTarget::FolderTrigger => SurfaceFocus::Mailbox(MailboxFocus::Folder),
            FocusTarget::AccountTrigger => SurfaceFocus::Mailbox(MailboxFocus::Account),
            FocusTarget::RemoveAccountButton(account_id) => SurfaceFocus::Preferences(
                PreferencesFocus::Remove(account_id.clone()),
            ),
            FocusTarget::ThreadDeleteButton(thread_id) => SurfaceFocus::Mailbox(
                MailboxFocus::RowTriage(thread_id.clone(), RowTriageControl::Delete),
            ),
            FocusTarget::OutboxRetryButton(_) => return None,
        };
        stops.iter().position(|stop| stop.target == target)
    }

    fn mirror_row_focus(&mut self, target: &SurfaceFocus) {
        match target {
            SurfaceFocus::Mailbox(MailboxFocus::Row(thread_id)) => {
                self.mailbox.focused_thread_row = Some(thread_id.clone());
                self.mailbox.focused_triage_control = None;
                self.mailbox.focused_draft_row = None;
                self.mailbox.focused_draft_discard = false;
            }
            SurfaceFocus::Mailbox(MailboxFocus::RowTriage(thread_id, control)) => {
                self.mailbox.focused_thread_row = Some(thread_id.clone());
                self.mailbox.focused_triage_control = Some(*control);
                self.mailbox.focused_draft_row = None;
                self.mailbox.focused_draft_discard = false;
            }
            SurfaceFocus::Mailbox(MailboxFocus::DraftRow(draft_id)) => {
                self.mailbox.focused_draft_row = Some(draft_id.clone());
                self.mailbox.focused_draft_discard = false;
                self.mailbox.focused_thread_row = None;
                self.mailbox.focused_triage_control = None;
            }
            SurfaceFocus::Mailbox(MailboxFocus::DraftDiscard(draft_id)) => {
                self.mailbox.focused_draft_row = Some(draft_id.clone());
                self.mailbox.focused_draft_discard = true;
                self.mailbox.focused_thread_row = None;
                self.mailbox.focused_triage_control = None;
            }
            _ => {
                self.mailbox.focused_thread_row = None;
                self.mailbox.focused_triage_control = None;
                self.mailbox.focused_draft_row = None;
                self.mailbox.focused_draft_discard = false;
            }
        }
    }
}

/// Stable per-account identity text input ids (custom ids avoid extra state).
pub(crate) fn identity_input_id(field: &'static str, account_id: &AccountId) -> Id {
    Id::from(format!("m41l-identity-{field}-{}", account_id.as_str()))
}

fn header_triage_message(
    control: RowTriageControl,
    folder: StandardFolder,
    is_unread: bool,
    is_starred: bool,
) -> Message {
    use mail_core::domain::ThreadTriageAction;
    let action = match control {
        RowTriageControl::ToggleRead => ThreadTriageAction::SetRead(is_unread),
        RowTriageControl::ToggleStar => ThreadTriageAction::SetStarred(!is_starred),
        RowTriageControl::Archive => ThreadTriageAction::ArchiveThreadInboxOnly,
        RowTriageControl::MarkNotJunk => ThreadTriageAction::MarkNotJunk,
        RowTriageControl::Delete => {
            if folder == StandardFolder::Trash {
                ThreadTriageAction::ExpungeFromTrash
            } else {
                ThreadTriageAction::MoveToTrash
            }
        }
    };
    Message::ReadingViewTriageRequested(action)
}

/// Maps surface keyboard navigation; text input composition and editors are left untouched.
pub(crate) fn map_surface_key_event(
    event: Event,
    status: event::Status,
    _window_id: window::Id,
) -> Option<Message> {
    if matches!(event, Event::Mouse(mouse::Event::ButtonPressed(_))) {
        return Some(Message::SurfaceClearFocus);
    }
    let Event::Keyboard(keyboard::Event::KeyPressed {
        key,
        modifiers,
        repeat,
        ..
    }) = event
    else {
        // InputMethod (Preedit/Commit) never activates a stop.
        return None;
    };
    if modifiers.control() || modifiers.alt() || modifiers.logo() {
        return None;
    }
    // Esc must work even when a focused text input captured the key, so it precedes the
    // `status` check; every other binding waits for an uncaptured key.
    if !repeat && matches!(key.as_ref(), keyboard::Key::Named(keyboard::key::Named::Escape)) {
        return Some(Message::SurfaceEscape);
    }
    if status != event::Status::Ignored {
        return None;
    }
    match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::Tab) => {
            Some(Message::SurfaceFocusMove(if modifiers.shift() {
                -1
            } else {
                1
            }))
        }
        keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Space)
            if !repeat =>
        {
            Some(Message::SurfaceActivateFocus)
        }
        keyboard::Key::Character(" ") if !repeat => Some(Message::SurfaceActivateFocus),
        _ => None,
    }
}
