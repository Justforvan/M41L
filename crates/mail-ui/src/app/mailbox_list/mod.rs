//! Primary `MailboxList` surface: state, discrete pagination, header chrome, and empty states.

mod controls;
mod drafts;
mod popovers;
mod thread_row;
mod triage;
mod view;

use std::collections::HashMap;
use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard;
use iced::widget::scrollable::AbsoluteOffset;
use iced::widget::{Id, operation};
use iced::{Task, window};
use mail_core::domain::{
    AccountId, AccountUnreadCount, DraftId, DraftListPage, DraftListQuery, FolderCounts,
    MailboxScope, StandardFolder, SyncConnectivity, ThreadId, ThreadListPage, ThreadListQuery,
};

use super::{AppState, Message, format_user_error};
use crate::theme::{icons, tokens};

pub use self::popovers::FloatingMenu;
pub(crate) use self::popovers::map_floating_menu_event;
#[cfg(test)]
pub(crate) use self::thread_row::format_row_timestamp;
#[cfg(test)]
pub(crate) use self::thread_row::row_column_split;
pub use self::thread_row::{RowTriageControl, triage_controls_for_folder};
#[cfg(test)]
pub(crate) use self::view::filter_chip_style;

/// Fixed discrete page size for both thread lists and the Drafts folder.
pub const MAILBOX_PAGE_SIZE: u64 = 25;

/// Compact page-bar slot used by the pagination footer on wide desktop windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PageNavItem {
    Page(u64),
    Ellipsis,
}

/// Computes compact page buttons with ellipses around `current_page` (0-based).
pub(crate) fn visible_page_items(current_page: u64, total_pages: u64) -> Vec<PageNavItem> {
    if total_pages == 0 {
        return Vec::new();
    }
    if total_pages <= 7 {
        return (0..total_pages).map(PageNavItem::Page).collect();
    }

    let last = total_pages - 1;
    let cur = current_page.min(last);
    let mut items = vec![PageNavItem::Page(0)];

    let (win_start, win_end) = if cur <= 2 {
        (1, 3)
    } else if cur + 3 >= total_pages {
        (last - 3, last - 1)
    } else {
        (cur - 1, cur + 1)
    };

    if win_start > 1 {
        items.push(PageNavItem::Ellipsis);
    }
    for p in win_start..=win_end {
        items.push(PageNavItem::Page(p));
    }
    if win_end + 1 < last {
        items.push(PageNavItem::Ellipsis);
    }
    items.push(PageNavItem::Page(last));
    items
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

/// Active mailbox navigation, Layer 3 popover, and paginated thread stream state.
pub struct MailboxListState {
    pub scope: MailboxScope,
    pub folder: StandardFolder,
    pub unread_only: bool,
    pub starred_only: bool,
    pub search_query: String,
    pub floating_menu: Option<FloatingMenu>,
    pub current_page: u64,
    pub page: ThreadListPage,
    pub draft_page: DraftListPage,
    pub folder_counts: FolderCounts,
    pub account_unread_counts: HashMap<AccountId, u64>,
    pub page_loaded: bool,
    pub page_loading: bool,
    pub draft_page_loaded: bool,
    pub draft_page_loading: bool,
    pub page_seq: u64,
    pub draft_page_seq: u64,
    pub counts_seq: u64,
    pub scroll_offset_y: f32,
    pub viewport_height: f32,
    pub scrollable_id: Id,
    pub hovered_thread: Option<ThreadId>,
    pub focused_thread_row: Option<ThreadId>,
    pub focused_triage_control: Option<RowTriageControl>,
    pub focused_draft_row: Option<DraftId>,
    pub focused_draft_discard: bool,
    pub in_flight_triage: usize,
    /// Landing from Onboarding shows the folder heading as the focused element.
    pub heading_focused: bool,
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
            current_page: 0,
            page: ThreadListPage::default(),
            draft_page: DraftListPage::default(),
            folder_counts: FolderCounts::default(),
            account_unread_counts: HashMap::new(),
            page_loaded: false,
            page_loading: false,
            draft_page_loaded: false,
            draft_page_loading: false,
            page_seq: 0,
            draft_page_seq: 0,
            counts_seq: 0,
            scroll_offset_y: 0.0,
            viewport_height: tokens::DEFAULT_WINDOW_HEIGHT,
            scrollable_id: Id::unique(),
            hovered_thread: None,
            focused_thread_row: None,
            focused_triage_control: None,
            focused_draft_row: None,
            focused_draft_discard: false,
            in_flight_triage: 0,
            heading_focused: false,
        }
    }

    pub fn total_pages_for(total_count: u64) -> u64 {
        total_count.div_ceil(MAILBOX_PAGE_SIZE)
    }

    pub fn clamp_page_for(current_page: u64, total_count: u64) -> u64 {
        let total_pages = Self::total_pages_for(total_count);
        if total_pages == 0 {
            0
        } else {
            current_page.min(total_pages - 1)
        }
    }

    pub fn active_total_count(&self) -> u64 {
        if self.folder == StandardFolder::Drafts {
            self.draft_page.total_count
        } else {
            self.page.total_count
        }
    }

    pub fn active_total_pages(&self) -> u64 {
        Self::total_pages_for(self.active_total_count())
    }

    pub fn page_item_range(
        offset: u64,
        rows_len: usize,
        total_count: u64,
    ) -> Option<(u64, u64, u64)> {
        if total_count == 0 || rows_len == 0 {
            return None;
        }
        let start = offset.saturating_add(1).min(total_count);
        let end = offset.saturating_add(rows_len as u64).min(total_count);
        Some((start, end, total_count))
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
        self.focused_draft_row = None;
        self.focused_draft_discard = false;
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
        if let Some(id) = &self.focused_draft_row
            && !self.draft_page.rows.iter().any(|row| &row.draft_id == id)
        {
            self.focused_draft_row = None;
            self.focused_draft_discard = false;
        }
    }

    pub fn reset_for_empty_accounts(&mut self) {
        self.scope = MailboxScope::AllMailboxes;
        self.folder = StandardFolder::Inbox;
        self.unread_only = false;
        self.starred_only = false;
        self.search_query.clear();
        self.floating_menu = None;
        self.current_page = 0;
        self.page = ThreadListPage::default();
        self.draft_page = DraftListPage::default();
        self.folder_counts = FolderCounts::default();
        self.account_unread_counts.clear();
        self.page_loaded = false;
        self.page_loading = false;
        self.draft_page_loaded = false;
        self.draft_page_loading = false;
        self.page_seq = self.page_seq.wrapping_add(1);
        self.draft_page_seq = self.draft_page_seq.wrapping_add(1);
        self.counts_seq = self.counts_seq.wrapping_add(1);
        self.scroll_offset_y = 0.0;
        self.heading_focused = false;
        self.clear_row_interactions();
    }

    /// Computes the discrete `(offset, limit)` slice for `current_page`.
    pub fn current_query_window(&self) -> (u64, u64) {
        (
            self.current_page.saturating_mul(MAILBOX_PAGE_SIZE),
            MAILBOX_PAGE_SIZE,
        )
    }

    /// Computes the discrete `(offset, limit)` slice for the local Drafts stream.
    pub fn current_draft_query_window(&self) -> (u64, u64) {
        (
            self.current_page.saturating_mul(MAILBOX_PAGE_SIZE),
            MAILBOX_PAGE_SIZE,
        )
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

    /// Accessible status label for the syncing skeleton; it is never painted as text.
    ///
    /// Iced 0.14 has no widget accessibility tree, so this accessor is the shipped
    /// widget-contract value the skeleton branch branches on and the tests assert.
    pub(crate) fn mailbox_skeleton_label(&self) -> Option<&'static str> {
        self.mailbox_stream_skeleton_active().then_some("Loading")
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
        if self.mailbox.folder == StandardFolder::Drafts {
            Task::batch([
                self.reload_draft_page_task(),
                self.reload_mailbox_counts_task(),
            ])
        } else {
            Task::batch([
                self.reload_thread_page_task(),
                self.reload_mailbox_counts_task(),
            ])
        }
    }

    pub(crate) fn reload_draft_page_task(&mut self) -> Task<Message> {
        if self.shutting_down || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        self.mailbox.draft_page_seq = self.mailbox.draft_page_seq.wrapping_add(1);
        self.mailbox.draft_page_loading = true;
        let seq = self.mailbox.draft_page_seq;
        let (offset, limit) = self.mailbox.current_draft_query_window();
        let query = DraftListQuery {
            scope: self.mailbox.scope.clone(),
            offset,
            limit,
        };
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.list_drafts(query)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            move |res| Message::DraftPageLoaded(seq, res),
        )
    }

    pub(super) fn handle_draft_page_loaded(
        &mut self,
        seq: u64,
        result: Result<DraftListPage, String>,
    ) -> Task<Message> {
        if self.shutting_down
            || self.mailbox.folder != StandardFolder::Drafts
            || seq != self.mailbox.draft_page_seq
        {
            return Task::none();
        }
        self.mailbox.draft_page_loading = false;
        match result {
            Ok(page) => {
                let total_count = page.total_count;
                let clamped =
                    MailboxListState::clamp_page_for(self.mailbox.current_page, total_count);
                let page_clamped = clamped != self.mailbox.current_page;
                self.mailbox.draft_page = page;
                self.mailbox.draft_page_loaded = true;
                if let Some(id) = &self.mailbox.focused_draft_row
                    && !self
                        .mailbox
                        .draft_page
                        .rows
                        .iter()
                        .any(|row| &row.draft_id == id)
                {
                    self.mailbox.focused_draft_row = None;
                    self.mailbox.focused_draft_discard = false;
                }
                if page_clamped {
                    self.mailbox.current_page = clamped;
                    self.mailbox.scroll_offset_y = 0.0;
                    let scroll_task = operation::scroll_to(
                        self.mailbox.scrollable_id.clone(),
                        AbsoluteOffset { x: 0.0, y: 0.0 },
                    );
                    if total_count > 0 {
                        return Task::batch([scroll_task, self.reload_draft_page_task()]);
                    }
                    return scroll_task;
                }
            }
            Err(err) => {
                tracing::error!(target: "mail_ui::mailbox", "draft_page_load_failed={err}");
                self.mailbox.draft_page_loaded = true;
                self.error_banner = Some(err);
            }
        }
        Task::none()
    }

    pub(crate) fn reload_thread_page_task(&mut self) -> Task<Message> {
        if self.shutting_down || self.snapshot.accounts.is_empty() {
            return Task::none();
        }
        self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
        self.mailbox.page_loading = true;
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
        if self.shutting_down
            || self.mailbox.folder == StandardFolder::Drafts
            || seq != self.mailbox.page_seq
        {
            return Task::none();
        }
        self.mailbox.page_loading = false;
        match result {
            Ok(page) => {
                let total_count = page.total_count;
                let clamped =
                    MailboxListState::clamp_page_for(self.mailbox.current_page, total_count);
                let page_clamped = clamped != self.mailbox.current_page;
                self.mailbox.page = page;
                self.mailbox.page_loaded = true;
                self.mailbox.reconcile_row_interactions();
                if page_clamped {
                    self.mailbox.current_page = clamped;
                    self.mailbox.scroll_offset_y = 0.0;
                    let scroll_task = operation::scroll_to(
                        self.mailbox.scrollable_id.clone(),
                        AbsoluteOffset { x: 0.0, y: 0.0 },
                    );
                    if total_count > 0 {
                        return Task::batch([scroll_task, self.reload_thread_page_task()]);
                    }
                    return scroll_task;
                }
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
}

/// Maps arrow/page row navigation. Tab, Enter/Space, and Esc are owned by the surface focus model.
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
        keyboard::Key::Named(keyboard::key::Named::PageUp) if !repeat => {
            Some(Message::MailboxPrevPage)
        }
        keyboard::Key::Named(keyboard::key::Named::PageDown) if !repeat => {
            Some(Message::MailboxNextPage)
        }
        _ => None,
    }
}
