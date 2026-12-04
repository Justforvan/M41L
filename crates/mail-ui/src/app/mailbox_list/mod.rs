//! Primary `MailboxList` surface: state, viewport virtualization, header chrome, and empty states.

mod popovers;
mod thread_row;
mod triage;
mod view;

use std::collections::HashMap;
use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard;
use iced::widget::scrollable::{AbsoluteOffset, Viewport};
use iced::widget::{Id, operation};
use iced::{Task, window};
use mail_core::domain::{
    AccountId, AccountUnreadCount, FolderCounts, MailboxScope, StandardFolder, SyncConnectivity,
    ThreadId, ThreadListPage, ThreadListQuery,
};

use super::modal::FocusTarget;
use super::{AppState, Message, format_user_error};
use crate::theme::{icons, tokens};

pub use self::popovers::FloatingMenu;
pub(crate) use self::popovers::map_floating_menu_event;
pub use self::thread_row::{RowTriageControl, triage_controls_for_folder};
#[cfg(test)]
pub(crate) use self::thread_row::format_row_timestamp;

/// Extra rows rendered above and below the visible viewport for smooth scrolling.
pub const VIRTUAL_OVERSCAN_ROWS: u64 = 8;

/// Computed virtualized slice and top/bottom spacer heights in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VirtualWindow {
    pub offset: u64,
    pub limit: u64,
    pub top_spacer_px: f32,
    pub bottom_spacer_px: f32,
}

/// Computes the visible + overscan row slice and deterministic spacer heights for `scrollable`.
pub fn compute_virtual_window(
    scroll_offset_y: f32,
    viewport_height: f32,
    total_count: u64,
    overscan_rows: u64,
) -> VirtualWindow {
    if total_count == 0 {
        return VirtualWindow {
            offset: 0,
            limit: 0,
            top_spacer_px: 0.0,
            bottom_spacer_px: 0.0,
        };
    }

    let stride = tokens::THREAD_ROW_STRIDE;
    let safe_y = if scroll_offset_y.is_finite() {
        scroll_offset_y.max(0.0)
    } else {
        0.0
    };
    let safe_h = if viewport_height.is_finite() && viewport_height > 0.0 {
        viewport_height
    } else {
        tokens::DEFAULT_WINDOW_HEIGHT
    };

    let first_visible = (safe_y / stride).floor() as u64;
    let visible_rows = ((safe_h / stride).ceil() as u64).saturating_add(1);
    let desired_limit = visible_rows
        .saturating_add(overscan_rows.saturating_mul(2))
        .max(20);

    let raw_offset = first_visible.saturating_sub(overscan_rows);
    let offset = if raw_offset >= total_count {
        total_count.saturating_sub(desired_limit)
    } else {
        raw_offset
    };

    let end = offset.saturating_add(desired_limit).min(total_count);
    let limit = end.saturating_sub(offset);
    let top_spacer_px = (offset as f32) * stride;
    let bottom_spacer_px = (total_count.saturating_sub(end) as f32) * stride;

    VirtualWindow {
        offset,
        limit,
        top_spacer_px,
        bottom_spacer_px,
    }
}

/// Returns the `1.65px` stroke icon paired with each canonical `StandardFolder`.
pub(crate) const fn folder_icon(folder: StandardFolder) -> icons::IconKind {
    match folder {
        StandardFolder::Inbox => icons::IconKind::Inbox,
        StandardFolder::Sent => icons::IconKind::Send,
        StandardFolder::Drafts => icons::IconKind::Drafts,
        StandardFolder::Archive => icons::IconKind::Archive,
        StandardFolder::Trash => icons::IconKind::Trash,
        StandardFolder::Junk => icons::IconKind::Junk,
    }
}

/// Active mailbox navigation, Layer 3 popover, and virtualized thread stream state.
pub struct MailboxListState {
    pub scope: MailboxScope,
    pub folder: StandardFolder,
    pub unread_only: bool,
    pub starred_only: bool,
    pub search_query: String,
    pub floating_menu: Option<FloatingMenu>,
    pub page: ThreadListPage,
    pub folder_counts: FolderCounts,
    pub account_unread_counts: HashMap<AccountId, u64>,
    pub page_loaded: bool,
    pub page_seq: u64,
    pub counts_seq: u64,
    pub scroll_offset_y: f32,
    pub viewport_height: f32,
    pub scrollable_id: Id,
    pub compose_notice: Option<String>,
    pub hovered_thread: Option<ThreadId>,
    pub focused_thread_row: Option<ThreadId>,
    pub focused_triage_control: Option<RowTriageControl>,
    pub in_flight_triage: usize,
}

impl Default for MailboxListState {
    fn default() -> Self {
        Self::new()
    }
}

impl MailboxListState {
    pub fn new() -> Self {
        Self {
            scope: MailboxScope::AllMailboxes,
            folder: StandardFolder::Inbox,
            unread_only: false,
            starred_only: false,
            search_query: String::new(),
            floating_menu: None,
            page: ThreadListPage::default(),
            folder_counts: FolderCounts::default(),
            account_unread_counts: HashMap::new(),
            page_loaded: false,
            page_seq: 0,
            counts_seq: 0,
            scroll_offset_y: 0.0,
            viewport_height: tokens::DEFAULT_WINDOW_HEIGHT,
            scrollable_id: Id::unique(),
            compose_notice: None,
            hovered_thread: None,
            focused_thread_row: None,
            focused_triage_control: None,
            in_flight_triage: 0,
        }
    }

    pub fn has_active_search(&self) -> bool {
        !self.search_query.trim().is_empty()
    }

    pub fn has_active_filters(&self) -> bool {
        self.unread_only || self.starred_only || self.has_active_search()
    }

    pub fn clear_row_interactions(&mut self) {
        self.hovered_thread = None;
        self.focused_thread_row = None;
        self.focused_triage_control = None;
    }

    pub fn reconcile_row_interactions(&mut self) {
        if let Some(id) = &self.hovered_thread
            && !self.page.rows.iter().any(|r| &r.thread_id == id)
        {
            self.hovered_thread = None;
        }
        if let Some(id) = &self.focused_thread_row
            && !self.page.rows.iter().any(|r| &r.thread_id == id)
        {
            self.focused_thread_row = None;
            self.focused_triage_control = None;
        }
        if let Some(ctrl) = self.focused_triage_control
            && !triage_controls_for_folder(self.folder).contains(&ctrl)
        {
            self.focused_triage_control = None;
        }
    }

    pub fn reset_for_empty_accounts(&mut self) {
        self.scope = MailboxScope::AllMailboxes;
        self.folder = StandardFolder::Inbox;
        self.unread_only = false;
        self.starred_only = false;
        self.search_query.clear();
        self.floating_menu = None;
        self.page = ThreadListPage::default();
        self.folder_counts = FolderCounts::default();
        self.account_unread_counts.clear();
        self.page_loaded = false;
        self.page_seq = self.page_seq.wrapping_add(1);
        self.counts_seq = self.counts_seq.wrapping_add(1);
        self.scroll_offset_y = 0.0;
        self.compose_notice = None;
        self.clear_row_interactions();
    }

    /// Computes the current query window `(offset, limit)` for the active scroll offset.
    pub fn current_query_window(&self) -> (u64, u64) {
        let stride = tokens::THREAD_ROW_STRIDE;
        let visible =
            (self.viewport_height.max(tokens::MIN_WINDOW_HEIGHT) / stride).ceil() as u64 + 1;
        let viewport_limit = visible
            .saturating_add(VIRTUAL_OVERSCAN_ROWS.saturating_mul(2))
            .max(30);
        if self.page.total_count == 0 {
            return (0, viewport_limit);
        }
        let win = compute_virtual_window(
            self.scroll_offset_y,
            self.viewport_height,
            self.page.total_count,
            VIRTUAL_OVERSCAN_ROWS,
        );
        (win.offset, win.limit.max(viewport_limit))
    }

    /// Returns `true` when the loaded slice does not cover the visible viewport at `scroll_offset_y`.
    pub fn needs_window_fetch(&self) -> bool {
        if self.page.total_count == 0 {
            return false;
        }
        let stride = tokens::THREAD_ROW_STRIDE;
        let first_visible = (self.scroll_offset_y.max(0.0) / stride).floor() as u64;
        let visible_rows = (self.viewport_height.max(1.0) / stride).ceil() as u64 + 1;
        let visible_end = first_visible
            .saturating_add(visible_rows)
            .min(self.page.total_count);
        let loaded_start = self.page.offset;
        let loaded_end = loaded_start.saturating_add(self.page.rows.len() as u64);
        first_visible < loaded_start || visible_end > loaded_end
    }
}

impl AppState {
    /// Returns `true` when initial empty-account sync skeletons should display instead of an empty state.
    pub(crate) fn is_initial_sync_skeleton_active(&self) -> bool {
        if self.mailbox.page.total_count > 0 || self.mailbox.folder == StandardFolder::Drafts {
            return false;
        }
        if !self.mailbox.page_loaded {
            return true;
        }
        if self.mailbox.has_active_filters() {
            return false;
        }
        let scoped_accounts: Vec<_> = match &self.mailbox.scope {
            MailboxScope::AllMailboxes => self.snapshot.accounts.iter().collect(),
            MailboxScope::Account(id) => self
                .snapshot
                .accounts
                .iter()
                .filter(|a| &a.account_id == id)
                .collect(),
        };

        scoped_accounts.iter().any(|acct| {
            let status = self.sync_statuses.get(&acct.account_id);
            let completed = status
                .map(|s| s.initial_sync_completed)
                .unwrap_or(acct.initial_sync_completed);
            let paused_or_missing = status.is_some_and(|s| {
                matches!(
                    s.connectivity,
                    SyncConnectivity::ManualPaused | SyncConnectivity::Offline
                ) || s.missing_credentials
            });
            !completed && !paused_or_missing
        })
    }

    /// Returns `true` when `All Clear` empty state is shown (which owns the single primary Compose CTA).
    pub(crate) fn is_all_clear_visible(&self) -> bool {
        self.mailbox.page.total_count == 0
            && !self.is_initial_sync_skeleton_active()
            && !self.mailbox.has_active_filters()
            && self.mailbox.folder == StandardFolder::Inbox
    }

    /// Offline banner label for the active scope: `Offline` or `Offline · N` (summed queued ops
    /// of offline accounts), `None` when no scoped account reports `Offline`.
    pub(crate) fn offline_banner_label(&self) -> Option<String> {
        let offline: Vec<_> = self
            .sync_statuses
            .values()
            .filter(|s| match &self.mailbox.scope {
                MailboxScope::AllMailboxes => true,
                MailboxScope::Account(id) => &s.account_id == id,
            })
            .filter(|s| s.connectivity == SyncConnectivity::Offline)
            .collect();
        if offline.is_empty() {
            return None;
        }
        let n: u64 = offline.iter().map(|s| s.pending_ops_count).sum();
        Some(if n == 0 {
            String::from("Offline")
        } else {
            format!("Offline · {n}")
        })
    }

    /// Dispatches parallel `ReadPool` queries for the current virtualized slice and folder/account counts.
    pub(crate) fn reload_mailbox_data_task(&mut self) -> Task<Message> {
        if self.shutting_down || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        Task::batch([
            self.reload_thread_page_task(),
            self.reload_mailbox_counts_task(),
        ])
    }

    pub(crate) fn reload_thread_page_task(&mut self) -> Task<Message> {
        if self.shutting_down || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
        let seq = self.mailbox.page_seq;
        let (offset, limit) = self.mailbox.current_query_window();
        let query = ThreadListQuery {
            scope: self.mailbox.scope.clone(),
            folder: self.mailbox.folder,
            unread_only: self.mailbox.unread_only,
            starred_only: self.mailbox.starred_only,
            search_query: self
                .mailbox
                .has_active_search()
                .then(|| self.mailbox.search_query.clone()),
            offset,
            limit,
        };
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.list_threads_page(query)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::ThreadPageLoaded(seq, res),
        )
    }

    pub(crate) fn reload_mailbox_counts_task(&mut self) -> Task<Message> {
        if self.shutting_down || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        self.mailbox.counts_seq = self.mailbox.counts_seq.wrapping_add(1);
        let seq = self.mailbox.counts_seq;
        let scope = self.mailbox.scope.clone();
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                let folders = core
                    .folder_counts(scope)
                    .await
                    .map_err(|err| format_user_error(&err))?;
                let unreads = core
                    .account_unread_counts()
                    .await
                    .map_err(|err| format_user_error(&err))?;
                Ok((folders, unreads))
            },
            move |res| Message::MailboxCountsLoaded(seq, res),
        )
    }

    pub(super) fn handle_thread_page_loaded(
        &mut self,
        seq: u64,
        result: Result<ThreadListPage, String>,
    ) -> Task<Message> {
        if self.shutting_down || seq < self.mailbox.page_seq {
            return Task::none();
        }
        match result {
            Ok(page) => {
                self.mailbox.page = page;
                self.mailbox.page_loaded = true;
                self.mailbox.reconcile_row_interactions();
            }
            Err(err) => {
                tracing::error!(target: "mail_ui::mailbox", "thread_page_load_failed={err}");
                self.mailbox.page_loaded = true;
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    pub(super) fn handle_mailbox_counts_loaded(
        &mut self,
        seq: u64,
        result: Result<(FolderCounts, Vec<AccountUnreadCount>), String>,
    ) -> Task<Message> {
        if self.shutting_down || seq < self.mailbox.counts_seq {
            return Task::none();
        }
        match result {
            Ok((folders, unreads)) => {
                self.mailbox.folder_counts = folders;
                self.mailbox.account_unread_counts = unreads
                    .into_iter()
                    .map(|entry| (entry.account_id, entry.unread_threads))
                    .collect();
            }
            Err(err) => {
                tracing::error!(target: "mail_ui::mailbox", "mailbox_counts_load_failed={err}");
            }
        }
        Task::none()
    }

    pub(super) fn handle_toggle_folder_dropdown(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        self.restored_focus = None;
        if matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::FolderDropdown { .. })
        ) {
            self.mailbox.floating_menu = None;
            self.restored_focus = Some(FocusTarget::FolderTrigger);
        } else {
            self.mailbox.hovered_thread = None;
            let active_idx = StandardFolder::ALL
                .iter()
                .position(|&f| f == self.mailbox.folder)
                .unwrap_or(0);
            self.mailbox.floating_menu = Some(FloatingMenu::FolderDropdown {
                highlighted: active_idx,
            });
        }
        Task::none()
    }

    pub(super) fn handle_toggle_account_popover(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        self.restored_focus = None;
        if matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::AccountPopover { .. })
        ) {
            self.mailbox.floating_menu = None;
            self.restored_focus = Some(FocusTarget::AccountTrigger);
        } else {
            self.mailbox.hovered_thread = None;
            let active_idx = match &self.mailbox.scope {
                MailboxScope::AllMailboxes => 0,
                MailboxScope::Account(id) => self
                    .snapshot
                    .accounts
                    .iter()
                    .position(|a| &a.account_id == id)
                    .map(|i| i + 1)
                    .unwrap_or(0),
            };
            self.mailbox.floating_menu = Some(FloatingMenu::AccountPopover {
                highlighted: active_idx,
            });
        }
        Task::none()
    }

    pub(super) fn handle_close_floating_menu(&mut self) -> Task<Message> {
        let Some(menu) = self.mailbox.floating_menu.take() else {
            return Task::none();
        };
        self.restored_focus = Some(match menu {
            FloatingMenu::FolderDropdown { .. } => FocusTarget::FolderTrigger,
            FloatingMenu::AccountPopover { .. } => FocusTarget::AccountTrigger,
        });
        Task::none()
    }

    pub(super) fn handle_floating_menu_move(&mut self, delta: isize) -> Task<Message> {
        let Some(mut menu) = self.mailbox.floating_menu else {
            return Task::none();
        };
        let count = match menu {
            FloatingMenu::FolderDropdown { .. } => StandardFolder::ALL.len(),
            FloatingMenu::AccountPopover { .. } => self.snapshot.accounts.len() + 2,
        };
        if count == 0 {
            return Task::none();
        }
        let cur = menu.highlighted() as isize;
        let next = (cur + delta).rem_euclid(count as isize) as usize;
        menu.set_highlighted(next);
        self.mailbox.floating_menu = Some(menu);
        Task::none()
    }

    pub(super) fn handle_floating_menu_activate(&mut self) -> Task<Message> {
        let Some(menu) = self.mailbox.floating_menu else {
            return Task::none();
        };
        match menu {
            FloatingMenu::FolderDropdown { highlighted } => {
                let folder = StandardFolder::ALL
                    .get(highlighted)
                    .copied()
                    .unwrap_or(StandardFolder::Inbox);
                self.handle_select_folder(folder)
            }
            FloatingMenu::AccountPopover { highlighted } => {
                if highlighted == 0 {
                    self.handle_select_mailbox_scope(MailboxScope::AllMailboxes)
                } else if highlighted <= self.snapshot.accounts.len() {
                    let acct_id = self.snapshot.accounts[highlighted - 1].account_id.clone();
                    self.handle_select_mailbox_scope(MailboxScope::Account(acct_id))
                } else {
                    self.handle_open_add_account_from_mailbox()
                }
            }
        }
    }

    pub(super) fn handle_select_folder(&mut self, folder: StandardFolder) -> Task<Message> {
        self.mailbox.floating_menu = None;
        self.restored_focus = Some(FocusTarget::FolderTrigger);
        self.mailbox.compose_notice = None;
        if self.mailbox.folder == folder && self.mailbox.page_loaded {
            return Task::none();
        }
        self.mailbox.folder = folder;
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.page = ThreadListPage::default();
        self.mailbox.page_loaded = false;
        self.mailbox.clear_row_interactions();
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        Task::batch([scroll_task, self.reload_thread_page_task()])
    }

    pub(super) fn handle_select_mailbox_scope(&mut self, scope: MailboxScope) -> Task<Message> {
        self.mailbox.floating_menu = None;
        self.restored_focus = Some(FocusTarget::AccountTrigger);
        self.mailbox.compose_notice = None;
        let scope = match scope {
            MailboxScope::Account(id)
                if !self.snapshot.accounts.iter().any(|a| a.account_id == id) =>
            {
                MailboxScope::AllMailboxes
            }
            other => other,
        };
        if self.mailbox.scope == scope && self.mailbox.page_loaded {
            return Task::none();
        }
        self.mailbox.scope = scope;
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.page = ThreadListPage::default();
        self.mailbox.page_loaded = false;
        self.mailbox.clear_row_interactions();
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        Task::batch([scroll_task, self.reload_mailbox_data_task()])
    }

    pub(super) fn handle_mailbox_scrolled(&mut self, viewport: Viewport) -> Task<Message> {
        self.mailbox.scroll_offset_y = viewport.absolute_offset().y.max(0.0);
        let h = viewport.bounds().height;
        if h.is_finite() && h > 0.0 {
            self.mailbox.viewport_height = h;
        }
        if self.mailbox.needs_window_fetch() {
            self.reload_thread_page_task()
        } else {
            Task::none()
        }
    }

    pub(super) fn handle_logo_scroll_to_top(&mut self) -> Task<Message> {
        self.mailbox.floating_menu = None;
        self.mailbox.scroll_offset_y = 0.0;
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        if self.mailbox.page.offset > 0 {
            Task::batch([scroll_task, self.reload_thread_page_task()])
        } else {
            scroll_task
        }
    }

    pub(super) fn handle_open_add_account_from_mailbox(&mut self) -> Task<Message> {
        self.mailbox.floating_menu = None;
        if self.shutting_down
            || self.modal.is_some()
            || self.sign_in.connecting
            || self.snapshot.accounts.is_empty()
        {
            return Task::none();
        }
        self.restored_focus = None;
        self.inspecting_removal = None;
        self.reset_sign_in(super::sign_in::SignInForm::new());
        self.error_banner = None;
        self.surface = super::ActiveSurface::SignIn;
        Task::none()
    }

    pub(super) fn handle_compose_requested(&mut self) -> Task<Message> {
        self.mailbox.floating_menu = None;
        // TODO(epic-4): Route to Composer surface once Epic 4 lands.
        self.mailbox.compose_notice =
            Some(String::from("Composer is coming in an upcoming update."));
        Task::none()
    }

    pub(super) fn handle_search_query_changed(&mut self, query: String) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.search_query = query;
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(super) fn handle_clear_search_query(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down || self.mailbox.search_query.is_empty() {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.search_query.clear();
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(super) fn handle_toggle_unread_filter(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.unread_only = !self.mailbox.unread_only;
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(super) fn handle_toggle_starred_filter(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.starred_only = !self.mailbox.starred_only;
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(super) fn handle_reset_mailbox_filters(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.unread_only = false;
        self.mailbox.starred_only = false;
        self.mailbox.search_query.clear();
        self.reset_scroll_and_reload_page(was_filtered)
    }

    fn reset_scroll_and_reload_page(&mut self, was_filtered: bool) -> Task<Message> {
        if was_filtered && !self.mailbox.has_active_filters() && self.mailbox.page.total_count == 0
        {
            self.mailbox.page_loaded = false;
        }
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.clear_row_interactions();
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        Task::batch([scroll_task, self.reload_thread_page_task()])
    }
}

pub(crate) fn map_mailbox_row_key_event(
    event: Event,
    status: event::Status,
    _window_id: window::Id,
) -> Option<Message> {
    if status != event::Status::Ignored {
        return None;
    }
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
    if !no_cmd_mods {
        return None;
    }
    match key.as_ref() {
        keyboard::Key::Named(keyboard::key::Named::ArrowDown) => {
            Some(Message::MailboxFocusRowMove(1))
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowUp) => {
            Some(Message::MailboxFocusRowMove(-1))
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowRight) => {
            Some(Message::MailboxFocusTriageMove(1))
        }
        keyboard::Key::Named(keyboard::key::Named::ArrowLeft) => {
            Some(Message::MailboxFocusTriageMove(-1))
        }
        keyboard::Key::Named(keyboard::key::Named::Tab) => {
            if modifiers.shift() {
                Some(Message::MailboxFocusTriageMove(-1))
            } else {
                Some(Message::MailboxFocusTriageMove(1))
            }
        }
        keyboard::Key::Named(keyboard::key::Named::Escape) if !repeat => {
            Some(Message::MailboxClearRowFocus)
        }
        keyboard::Key::Named(keyboard::key::Named::Enter | keyboard::key::Named::Space)
        | keyboard::Key::Character(" ")
            if !repeat =>
        {
            Some(Message::MailboxActivateFocusedTriage)
        }
        _ => None,
    }
}
