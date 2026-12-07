//! Surface-level keyboard focus: ordered stops, Tab/Shift+Tab traversal, Enter/Space activation.
//!
//! Stops are rebuilt from current state on every key event so a stale list can never strand
//! focus. Text stops carry a widget `Id` and are focused with `operation::focus`; they are
//! skipped by Enter/Space so Iced keeps inserting text while an IME composition is active.

mod mailbox;
mod message_view;
mod onboarding;
mod preferences;
mod sign_in;

use iced::event::{self, Event};
use iced::keyboard;
use iced::mouse;
use iced::widget::scrollable::{AbsoluteOffset, RelativeOffset};
use iced::widget::{Id, operation};
use iced::{Task, window};
use mail_core::domain::{
    AccountId, AttachmentId, DraftId, MessageId, ProviderKind, SenderIdentityId, StandardFolder,
    SyncInterval, ThreadId, TlsMode,
};
use mail_core::service::SetupProtocol;

use super::mailbox_list::RowTriageControl;
use super::modal::FocusTarget;
use super::{ActiveSurface, AppState, Message};
use crate::theme::tokens;

/// Widget ids for the Edit Account text stops (`Id::new` only accepts `&'static str`).
pub(crate) const SIGN_IN_EMAIL_ID: &str = "m41l-sign-in-email";
pub(crate) const SIGN_IN_PASSWORD_ID: &str = "m41l-sign-in-password";
pub(crate) const SIGN_IN_NAME_ID: &str = "m41l-sign-in-name";
pub(crate) const SIGN_IN_IMAP_HOST_ID: &str = "m41l-sign-in-imap-host";
pub(crate) const SIGN_IN_IMAP_PORT_ID: &str = "m41l-sign-in-imap-port";
pub(crate) const SIGN_IN_IMAP_USER_ID: &str = "m41l-sign-in-imap-user";
pub(crate) const SIGN_IN_SMTP_HOST_ID: &str = "m41l-sign-in-smtp-host";
pub(crate) const SIGN_IN_SMTP_PORT_ID: &str = "m41l-sign-in-smtp-port";
pub(crate) const SIGN_IN_SMTP_USER_ID: &str = "m41l-sign-in-smtp-user";
pub(crate) const ONBOARDING_EMAIL_ID: &str = "m41l-onboarding-email";
pub(crate) const ONBOARDING_PASSWORD_ID: &str = "m41l-onboarding-password";
pub(crate) const ONBOARDING_IMAP_HOST_ID: &str = "m41l-onboarding-imap-host";
pub(crate) const ONBOARDING_SMTP_HOST_ID: &str = "m41l-onboarding-smtp-host";
pub(crate) const ONBOARDING_IMAP_PORT_ID: &str = "m41l-onboarding-imap-port";
pub(crate) const ONBOARDING_SMTP_PORT_ID: &str = "m41l-onboarding-smtp-port";
pub(crate) const ONBOARDING_IMAP_USER_ID: &str = "m41l-onboarding-imap-user";
pub(crate) const ONBOARDING_SMTP_USER_ID: &str = "m41l-onboarding-smtp-user";
pub(crate) const ONBOARDING_IMAP_PASSWORD_ID: &str = "m41l-onboarding-imap-password";
pub(crate) const ONBOARDING_SMTP_PASSWORD_ID: &str = "m41l-onboarding-smtp-password";
pub(crate) const MAILBOX_SEARCH_ID: &str = "m41l-mailbox-search";
pub(crate) const ONBOARDING_SCROLL_ID: &str = "m41l-onboarding-scroll";
pub(crate) const PREFERENCES_SCROLL_ID: &str = "m41l-preferences-scroll";
pub(crate) const SIGN_IN_SCROLL_ID: &str = "m41l-sign-in-scroll";
const SURFACE_BLUR_ID: &str = "m41l-surface-blur";

/// Drops Iced widget focus so the surface focus model owns the next key event.
pub(crate) fn blur_surface_focus() -> Task<Message> {
    operation::focus(Id::new(SURFACE_BLUR_ID))
}

/// One visual-order keyboard stop on the Onboarding canvas or its help modal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OnboardingFocus {
    Back,
    ProviderHelp,
    ProviderTile(ProviderKind),
    ImapHost,
    SmtpHost,
    AdvancedToggle,
    ShowTiles,
    ImapPort,
    SmtpPort,
    ImapTls(TlsMode),
    SmtpTls(TlsMode),
    ImapUsername,
    SmtpUsername,
    ImapPassword,
    SmtpPassword,
    ImapEye,
    SmtpEye,
    Email,
    Password,
    PasswordHelp,
    PasswordEye,
    MismatchChip(ProviderKind),
    Primary,
    StatusRegion,
    RowHelp(SetupProtocol),
    EditDetails,
    SaveHelp,
    HelpClose,
    HelpCopy,
    HelpLink,
    HelpDone,
}

/// One visual-order keyboard stop on the Edit Account form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignInFocus {
    Back,
    Preset(ProviderKind),
    Email,
    Password,
    DisplayName,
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
    /// The inline Quick Reply dock; activation hands keyboard ownership to the dock.
    QuickReply,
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
    /// Folders account selector shown only with 2+ accounts (Enter/Space cycles accounts).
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
    Onboarding(OnboardingFocus),
}

/// A rebuilt focus stop: its identity, activation message, and optional text widget id.
pub(crate) struct FocusStop {
    pub target: SurfaceFocus,
    pub activate: Option<Message>,
    pub text_id: Option<Id>,
}

/// Keyboard listener that owns events for the active surface state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SurfaceListenerMode {
    Modal,
    FloatingMenu,
    Composer,
    QuickReply,
    Surface,
}

/// Scroll adjustment paired with a keyboard focus move on a scrollable surface.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FocusScroll {
    Absolute { id: Id, y: f32 },
    Relative { id: Id, y: f32 },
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

fn is_onboarding_body_stop(target: &SurfaceFocus) -> bool {
    matches!(
        target,
        SurfaceFocus::Onboarding(focus)
            if !matches!(
                focus,
                OnboardingFocus::Back
                    | OnboardingFocus::Primary
                    | OnboardingFocus::EditDetails
                    | OnboardingFocus::SaveHelp
                    | OnboardingFocus::HelpClose
                    | OnboardingFocus::HelpCopy
                    | OnboardingFocus::HelpLink
                    | OnboardingFocus::HelpDone
            )
    )
}

fn is_message_view_body_stop(target: &SurfaceFocus) -> bool {
    matches!(
        target,
        SurfaceFocus::MessageView(
            MessageViewFocus::LoadImages(_)
                | MessageViewFocus::AttachmentSave(_, _)
                | MessageViewFocus::AttachmentOpen(_, _)
                | MessageViewFocus::QuickReply
        )
    )
}

fn relative_body_offset(
    stops: &[FocusStop],
    target: &SurfaceFocus,
    in_body: impl Fn(&SurfaceFocus) -> bool,
) -> Option<f32> {
    let mut total = 0usize;
    let mut matched = None;
    for stop in stops {
        if !in_body(&stop.target) {
            continue;
        }
        if &stop.target == target {
            matched = Some(total);
        }
        total += 1;
    }
    let pos = matched?;
    Some(if total <= 1 {
        0.0
    } else {
        (pos as f32) / ((total - 1) as f32)
    })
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
            ActiveSurface::Onboarding => self.onboarding_focus_stops(),
            ActiveSurface::Composer => Vec::new(),
        }
    }

    /// Picks the single keyboard listener for the active surface.
    pub(super) fn surface_listener_mode(&self) -> SurfaceListenerMode {
        if self.modal.is_some() {
            SurfaceListenerMode::Modal
        } else if self.mailbox.floating_menu.is_some() {
            SurfaceListenerMode::FloatingMenu
        } else if self.surface == ActiveSurface::Composer && self.composer.is_some() {
            SurfaceListenerMode::Composer
        } else if self.surface == ActiveSurface::MessageView
            && self.message_view.quick_reply.focus.is_some()
        {
            // The dock owns Tab/Enter only while it holds its own focus; an open draft alone
            // must never hide the header and Back stops from Tab.
            SurfaceListenerMode::QuickReply
        } else {
            SurfaceListenerMode::Surface
        }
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
        // Leaving the Email field reveals the advisory domain chip.
        if matches!(
            self.surface_focus,
            Some(SurfaceFocus::Onboarding(OnboardingFocus::Email))
        ) && let Some(session) = self.onboarding.as_mut()
        {
            session.email_touched = true;
        }
        self.mailbox.heading_focused = false;
        self.surface_focus = Some(target.clone());
        self.restored_focus = None;
        self.mirror_row_focus(&target);
        let focus_task = match text_id {
            Some(id) => operation::focus(id),
            None => operation::focus(Id::new(SURFACE_BLUR_ID)),
        };
        match self.scroll_for_focus_stop(&stops, &target) {
            Some(FocusScroll::Absolute { id, y }) => Task::batch([
                focus_task,
                operation::scroll_to(
                    id,
                    AbsoluteOffset {
                        x: None,
                        y: Some(y),
                    },
                ),
            ]),
            Some(FocusScroll::Relative { id, y }) => Task::batch([
                focus_task,
                operation::snap_to(
                    id,
                    RelativeOffset {
                        x: None,
                        y: Some(y),
                    },
                ),
            ]),
            None => focus_task,
        }
    }

    /// Computes the scroll-into-view target for `target`, leaving fixed chrome untouched.
    pub(crate) fn scroll_for_focus_stop(
        &self,
        stops: &[FocusStop],
        target: &SurfaceFocus,
    ) -> Option<FocusScroll> {
        match target {
            SurfaceFocus::Mailbox(MailboxFocus::Row(id) | MailboxFocus::RowTriage(id, _)) => self
                .mailbox
                .page
                .rows
                .iter()
                .position(|row| &row.thread_id == id)
                .map(|idx| FocusScroll::Absolute {
                    id: self.mailbox.scrollable_id.clone(),
                    y: (idx as f32) * tokens::THREAD_ROW_STRIDE,
                }),
            SurfaceFocus::Mailbox(MailboxFocus::DraftRow(id) | MailboxFocus::DraftDiscard(id)) => {
                self.mailbox
                    .draft_page
                    .rows
                    .iter()
                    .position(|row| &row.draft_id == id)
                    .map(|idx| FocusScroll::Absolute {
                        id: self.mailbox.scrollable_id.clone(),
                        y: (idx as f32) * tokens::THREAD_ROW_STRIDE,
                    })
            }
            SurfaceFocus::Mailbox(_) => None,
            SurfaceFocus::Preferences(_) => {
                relative_body_offset(stops, target, |_| true).map(|y| FocusScroll::Relative {
                    id: Id::new(PREFERENCES_SCROLL_ID),
                    y,
                })
            }
            SurfaceFocus::SignIn(_) => {
                relative_body_offset(stops, target, |_| true).map(|y| FocusScroll::Relative {
                    id: Id::new(SIGN_IN_SCROLL_ID),
                    y,
                })
            }
            SurfaceFocus::Onboarding(_) => {
                relative_body_offset(stops, target, is_onboarding_body_stop).map(|y| {
                    FocusScroll::Relative {
                        id: Id::new(ONBOARDING_SCROLL_ID),
                        y,
                    }
                })
            }
            SurfaceFocus::MessageView(MessageViewFocus::QuickReply) => {
                Some(FocusScroll::Relative {
                    id: self.message_view.scrollable_id.clone(),
                    y: 1.0,
                })
            }
            SurfaceFocus::MessageView(_) => {
                relative_body_offset(stops, target, is_message_view_body_stop).map(|y| {
                    FocusScroll::Relative {
                        id: self.message_view.scrollable_id.clone(),
                        y,
                    }
                })
            }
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
        if matches!(
            self.surface_focus,
            Some(SurfaceFocus::Onboarding(OnboardingFocus::Email))
        ) && let Some(session) = self.onboarding.as_mut()
        {
            session.email_touched = true;
        }
        self.surface_focus = None;
        self.mailbox.heading_focused = false;
        self.mailbox.focused_thread_row = None;
        self.mailbox.focused_triage_control = None;
        self.mailbox.focused_draft_row = None;
        self.mailbox.focused_draft_discard = false;
        if self.restored_focus.is_some() {
            return Task::done(Message::ClearRestoredFocus);
        }
        Task::none()
    }

    /// Layered Esc: help modal, modal, floating menu, then active search before any focus cleanup.
    pub(crate) fn handle_surface_escape(&mut self) -> Task<Message> {
        if self.modal.is_some() {
            return self.handle_modal_dismissed();
        }
        if self.surface == ActiveSurface::Onboarding {
            if self
                .onboarding
                .as_ref()
                .is_some_and(|session| session.help.is_some())
            {
                return self.handle_onboarding_close_help();
            }
            return self.handle_onboarding_back();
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
            // Text and status stops keep Enter as the step's primary action on Onboarding.
            None if self.surface == ActiveSurface::Onboarding => {
                self.update(Message::OnboardingPrimaryPressed)
            }
            None => Task::none(),
        }
    }

    fn restored_focus_stop_index(&self, stops: &[FocusStop]) -> Option<usize> {
        let target = match self.restored_focus.as_ref()? {
            FocusTarget::FolderTrigger => SurfaceFocus::Mailbox(MailboxFocus::Folder),
            FocusTarget::AccountTrigger => SurfaceFocus::Mailbox(MailboxFocus::Account),
            FocusTarget::RemoveAccountButton(account_id) => {
                SurfaceFocus::Preferences(PreferencesFocus::Remove(account_id.clone()))
            }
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
    if !repeat
        && matches!(
            key.as_ref(),
            keyboard::Key::Named(keyboard::key::Named::Escape)
        )
    {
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
