//! Primary `MailboxList` surface: state, viewport virtualization, header chrome, and empty states.

mod popovers;
mod thread_row;

use std::collections::HashMap;
use std::sync::Arc;

use iced::event::{self, Event};
use iced::keyboard;
use iced::widget::scrollable::{AbsoluteOffset, Viewport};
use iced::widget::{
    Id, Svg, button, column, container, operation, row, scrollable, space, stack, svg, text,
    tooltip,
};
use iced::{Alignment, Background, Border, Color, Element, Fill, Padding, Shadow, Task, window};
use mail_core::domain::{
    AccountId, AccountUnreadCount, FolderCounts, MailboxScope, StandardFolder, SyncConnectivity,
    ThreadId, ThreadListPage, ThreadListQuery, ThreadTriageAction, TriageOutcome,
};

use super::modal::{ConfirmationModal, FocusTarget};
use super::widgets::{
    IconButtonStyle, account_monogram, hairline_rule, inline_status_strip, primary_pill_style,
    quiet_scrollbar_style, tooltip_icon_button,
};
use super::{AppState, Message, format_user_error};
use crate::theme::{icons, tokens};

pub use self::popovers::FloatingMenu;
pub(crate) use self::popovers::map_floating_menu_event;
pub use self::thread_row::{RowTriageControl, triage_controls_for_folder};
#[cfg(test)]
pub(crate) use self::thread_row::format_row_timestamp;
use self::thread_row::{ThreadRowViewState, view_skeleton_rows, view_thread_row};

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
        let total = if self.page.total_count > 0 {
            self.page.total_count
        } else {
            // Before total_count is known, request an initial viewport + overscan page from offset 0.
            let stride = tokens::THREAD_ROW_STRIDE;
            let visible = (self.viewport_height.max(tokens::MIN_WINDOW_HEIGHT) / stride).ceil()
                as u64
                + 1;
            let limit = visible
                .saturating_add(VIRTUAL_OVERSCAN_ROWS.saturating_mul(2))
                .max(30);
            return (0, limit);
        };
        let win = compute_virtual_window(
            self.scroll_offset_y,
            self.viewport_height,
            total,
            VIRTUAL_OVERSCAN_ROWS,
        );
        (win.offset, win.limit.max(20))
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

    pub(super) fn handle_thread_row_hovered(&mut self, thread_id: ThreadId) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        self.mailbox.hovered_thread = Some(thread_id);
        Task::none()
    }

    pub(super) fn handle_thread_row_hover_exited(&mut self, thread_id: ThreadId) -> Task<Message> {
        if self.mailbox.hovered_thread.as_ref() == Some(&thread_id) {
            self.mailbox.hovered_thread = None;
        }
        Task::none()
    }

    pub(super) fn handle_mailbox_focus_row_move(&mut self, delta: isize) -> Task<Message> {
        if self.shutting_down
            || self.modal.is_some()
            || self.mailbox.floating_menu.is_some()
            || self.mailbox.page.rows.is_empty()
        {
            return Task::none();
        }
        self.restored_focus = None;
        let len = self.mailbox.page.rows.len();
        let next_idx = match self
            .mailbox
            .focused_thread_row
            .as_ref()
            .and_then(|id| self.mailbox.page.rows.iter().position(|r| &r.thread_id == id))
        {
            Some(cur) => ((cur as isize) + delta).rem_euclid(len as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    len - 1
                }
            }
        };
        self.mailbox.focused_thread_row = Some(self.mailbox.page.rows[next_idx].thread_id.clone());
        self.mailbox.focused_triage_control = None;
        Task::none()
    }

    pub(super) fn handle_mailbox_focus_triage_move(&mut self, delta: isize) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        if self.mailbox.focused_thread_row.is_none() {
            return Task::none();
        }
        let controls = triage_controls_for_folder(self.mailbox.folder);
        if controls.is_empty() {
            self.mailbox.focused_triage_control = None;
            return Task::none();
        }
        self.restored_focus = None;
        let next_idx = match self
            .mailbox
            .focused_triage_control
            .and_then(|cur| controls.iter().position(|&c| c == cur))
        {
            Some(cur) => ((cur as isize) + delta).rem_euclid(controls.len() as isize) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    controls.len() - 1
                }
            }
        };
        self.mailbox.focused_triage_control = Some(controls[next_idx]);
        Task::none()
    }

    pub(super) fn handle_mailbox_activate_focused_triage(&mut self) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() || self.mailbox.floating_menu.is_some() {
            return Task::none();
        }
        let Some(thread_id) = self.mailbox.focused_thread_row.clone() else {
            return Task::none();
        };
        let Some(ctrl) = self.mailbox.focused_triage_control else {
            return Task::none();
        };
        let Some(row) = self
            .mailbox
            .page
            .rows
            .iter()
            .find(|r| r.thread_id == thread_id)
            .cloned()
        else {
            return Task::none();
        };
        match ctrl {
            RowTriageControl::ToggleRead => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::SetRead(row.is_unread),
            ),
            RowTriageControl::ToggleStar => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::SetStarred(!row.is_starred),
            ),
            RowTriageControl::Archive => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::ArchiveThreadInboxOnly,
            ),
            RowTriageControl::MarkNotJunk => self.handle_thread_triage_requested(
                row.account_id,
                row.thread_id,
                ThreadTriageAction::MarkNotJunk,
            ),
            RowTriageControl::Delete => {
                if self.mailbox.folder == StandardFolder::Trash {
                    self.handle_request_expunge_from_trash(row.account_id, row.thread_id, row.subject)
                } else {
                    self.handle_thread_triage_requested(
                        row.account_id,
                        row.thread_id,
                        ThreadTriageAction::MoveToTrash,
                    )
                }
            }
        }
    }

    pub(super) fn handle_mailbox_clear_row_focus(&mut self) -> Task<Message> {
        self.mailbox.focused_thread_row = None;
        self.mailbox.focused_triage_control = None;
        if matches!(self.restored_focus, Some(FocusTarget::ThreadDeleteButton(_))) {
            self.restored_focus = None;
        }
        Task::none()
    }

    pub(super) fn handle_request_expunge_from_trash(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
        subject: String,
    ) -> Task<Message> {
        if self.surface != super::ActiveSurface::MailboxList
            || self.shutting_down
            || self.modal.is_some()
            || self.mailbox.floating_menu.is_some()
            || self.mailbox.folder != StandardFolder::Trash
        {
            return Task::none();
        }
        self.restored_focus = None;
        self.mailbox.hovered_thread = None;
        self.modal = Some(ConfirmationModal::for_expunge_from_trash(
            account_id, thread_id, subject,
        ));
        Task::none()
    }

    pub(super) fn handle_thread_triage_requested(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
        action: ThreadTriageAction,
    ) -> Task<Message> {
        if self.surface != super::ActiveSurface::MailboxList
            || self.shutting_down
            || self.modal.is_some()
            || self.mailbox.floating_menu.is_some()
        {
            return Task::none();
        }
        let active_folder = self.mailbox.folder;
        if active_folder == StandardFolder::Drafts
            || (action == ThreadTriageAction::ArchiveThreadInboxOnly
                && active_folder != StandardFolder::Inbox)
            || (action == ThreadTriageAction::MarkNotJunk && active_folder != StandardFolder::Junk)
        {
            return Task::none();
        }
        if action == ThreadTriageAction::ExpungeFromTrash
            || (action == ThreadTriageAction::MoveToTrash && active_folder == StandardFolder::Trash)
        {
            let subject = self
                .mailbox
                .page
                .rows
                .iter()
                .find(|r| r.thread_id == thread_id)
                .map(|r| r.subject.clone())
                .unwrap_or_default();
            return self.handle_request_expunge_from_trash(account_id, thread_id, subject);
        }

        // Invalidate any in-flight page load so it cannot overwrite the optimistic mutation.
        self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);

        // Optimistically update the visible slice immediately before async SQLite commit returns.
        match action {
            ThreadTriageAction::SetRead(read) => {
                if let Some(row) = self
                    .mailbox
                    .page
                    .rows
                    .iter_mut()
                    .find(|r| r.thread_id == thread_id)
                {
                    row.is_unread = !read;
                }
            }
            ThreadTriageAction::SetStarred(starred) => {
                if let Some(row) = self
                    .mailbox
                    .page
                    .rows
                    .iter_mut()
                    .find(|r| r.thread_id == thread_id)
                {
                    row.is_starred = starred;
                }
            }
            ThreadTriageAction::ArchiveThreadInboxOnly
            | ThreadTriageAction::MoveToTrash
            | ThreadTriageAction::MarkNotJunk => {
                let before = self.mailbox.page.rows.len();
                self.mailbox.page.rows.retain(|r| r.thread_id != thread_id);
                if self.mailbox.page.rows.len() < before {
                    self.mailbox.page.total_count = self.mailbox.page.total_count.saturating_sub(1);
                }
                if self.mailbox.hovered_thread.as_ref() == Some(&thread_id) {
                    self.mailbox.hovered_thread = None;
                }
                if self.mailbox.focused_thread_row.as_ref() == Some(&thread_id) {
                    self.mailbox.focused_thread_row = None;
                    self.mailbox.focused_triage_control = None;
                }
            }
            ThreadTriageAction::ExpungeFromTrash => unreachable!(),
        }

        self.mailbox.in_flight_triage = self.mailbox.in_flight_triage.saturating_add(1);
        let core = Arc::clone(&self.core);
        Task::perform(
            async move {
                core.triage_thread(&account_id, &thread_id, active_folder, action)
                    .await
                    .map_err(|err| format_user_error(&err))
            },
            Message::ThreadTriageCompleted,
        )
    }

    pub(super) fn handle_thread_triage_completed(
        &mut self,
        result: Result<TriageOutcome, String>,
    ) -> Task<Message> {
        self.mailbox.in_flight_triage = self.mailbox.in_flight_triage.saturating_sub(1);
        if self.shutting_down {
            return Task::none();
        }
        let is_err = result.is_err();
        if let Err(err) = result {
            self.error_banner = Some(err);
        }
        if self.mailbox.in_flight_triage == 0 || is_err {
            self.reload_mailbox_data_task()
        } else {
            Task::none()
        }
    }

    pub(super) fn view_mailbox_list(&self) -> Element<'_, Message> {
        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let icon_btn_size = tokens::icon_button_size(self.window_width);
        let all_clear = self.is_all_clear_visible();

        let logo_svg = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_INBOX_WIDTH)
            .height(tokens::LOGO_INBOX_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let logo_btn = tooltip(
            button(logo_svg)
                .padding(tokens::SPACE_1)
                .style(|_theme, status| header_trigger_style(false, status))
                .on_press(Message::LogoScrollToTop),
            text("Scroll to top")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_PRIMARY),
            tooltip::Position::Bottom,
        )
        .style(|_theme| super::widgets::icon_tooltip_style());

        let folder_open = matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::FolderDropdown { .. })
        );
        let folder_focused =
            folder_open || matches!(self.restored_focus, Some(FocusTarget::FolderTrigger));

        let folder_trigger = button(
            row![
                text(self.mailbox.folder.label())
                    .size(tokens::HEADLINE_LG.size)
                    .line_height(tokens::HEADLINE_LG.line_height)
                    .font(tokens::HEADLINE_LG.font)
                    .color(tokens::INK_PRIMARY),
                icons::icon(
                    icons::IconKind::ChevronDown,
                    icons::ICON_SIZE,
                    tokens::INK_SECONDARY,
                ),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .padding(Padding {
            top: tokens::SPACE_1,
            bottom: tokens::SPACE_1,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| header_trigger_style(folder_focused, status))
        .on_press(Message::ToggleFolderDropdown);

        let is_syncing = self
            .sync_statuses
            .values()
            .any(|s| s.connectivity == SyncConnectivity::Syncing);

        let sync_btn = tooltip_icon_button(
            icons::IconKind::Sync,
            icons::ICON_SIZE,
            icon_btn_size,
            "Sync",
            IconButtonStyle::Normal { active: is_syncing },
            (!self.shutting_down).then_some(Message::ManualSyncRequested),
            tooltip::Position::Bottom,
        );

        let prefs_btn = tooltip_icon_button(
            icons::IconKind::Preferences,
            icons::ICON_SIZE,
            icon_btn_size,
            "Preferences",
            IconButtonStyle::Normal { active: false },
            Some(Message::OpenPreferences),
            tooltip::Position::Bottom,
        );

        let account_open = matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::AccountPopover { .. })
        );
        let account_focused =
            account_open || matches!(self.restored_focus, Some(FocusTarget::AccountTrigger));

        let (scope_monogram, scope_word) = match &self.mailbox.scope {
            MailboxScope::AllMailboxes => (String::from("A"), String::from("All")),
            MailboxScope::Account(id) => self
                .snapshot
                .accounts
                .iter()
                .find(|a| &a.account_id == id)
                .map(|a| (account_monogram(&a.display_name), a.display_name.clone()))
                .unwrap_or_else(|| (String::from("A"), String::from("All"))),
        };

        let header_avatar = container(
            text(scope_monogram)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::FONT_SANS_SEMI_BOLD)
                .color(tokens::ON_PRIMARY),
        )
        .width(tokens::AVATAR_HEADER_SIZE)
        .height(tokens::AVATAR_HEADER_SIZE)
        .center_x(tokens::AVATAR_HEADER_SIZE)
        .center_y(tokens::AVATAR_HEADER_SIZE)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::PRIMARY)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        });

        let account_trigger = button(
            row![
                header_avatar,
                text(scope_word)
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font)
                    .color(tokens::INK_PRIMARY),
                icons::icon(
                    icons::IconKind::ChevronDown,
                    icons::ICON_SIZE_SM,
                    tokens::INK_SECONDARY,
                ),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .padding(Padding {
            top: tokens::SPACE_1,
            bottom: tokens::SPACE_1,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| header_trigger_style(account_focused, status))
        .on_press(Message::ToggleAccountPopover);

        let mut header = row![
            logo_btn,
            folder_trigger,
            space().width(Fill),
            sync_btn,
            prefs_btn,
            account_trigger,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center)
        .width(Fill);

        // Strictly ONE primary Compose CTA visible at a time: hide top-right pill during All Clear.
        if !all_clear {
            header = header.push(compose_pill_button(icon_btn_size));
        }

        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_4);

        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }

        if let Some(label) = self.offline_banner_label() {
            body = body.push(super::widgets::view_warning_banner(label));
        }

        if let Some(notice) = self.mailbox.compose_notice.as_deref() {
            body = body.push(
                row![
                    inline_status_strip(
                        icons::IconKind::Compose,
                        notice,
                        tokens::PRIMARY_STRONG,
                        tokens::PRIMARY_SOFT,
                    ),
                    space().width(Fill),
                    tooltip_icon_button(
                        icons::IconKind::Close,
                        icons::ICON_SIZE_SM,
                        tokens::AVATAR_HEADER_SIZE,
                        "Dismiss",
                        IconButtonStyle::Normal { active: false },
                        Some(Message::DismissComposeNotice),
                        tooltip::Position::Left,
                    ),
                ]
                .align_y(Alignment::Center)
                .width(Fill),
            );
        }

        let main_area = self.view_mailbox_stream_area(icon_btn_size, is_syncing);
        body = body.push(main_area).width(Fill).height(Fill);

        let base = container(body)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_6,
                left: gutter_x,
                right: gutter_x,
            });

        if let Some(menu) = self.mailbox.floating_menu {
            stack![base, self.view_floating_menu_overlay(menu)]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            base.into()
        }
    }

    fn view_mailbox_stream_area(
        &self,
        icon_btn_size: f32,
        is_syncing: bool,
    ) -> Element<'_, Message> {
        if self.is_initial_sync_skeleton_active() {
            return view_skeleton_rows();
        }

        if self.mailbox.page.total_count == 0 {
            if self.mailbox.folder == StandardFolder::Inbox {
                let quiet_sync = tooltip_icon_button(
                    icons::IconKind::Sync,
                    icons::ICON_SIZE,
                    icon_btn_size,
                    "Sync",
                    IconButtonStyle::Normal { active: is_syncing },
                    (!self.shutting_down).then_some(Message::ManualSyncRequested),
                    tooltip::Position::Bottom,
                );
                let actions = row![compose_pill_button(tokens::MIN_TAP_TARGET), quiet_sync]
                    .spacing(tokens::SPACE_3)
                    .align_y(Alignment::Center);

                return container(
                    column![
                        text("All Clear")
                            .size(tokens::DISPLAY_LG.size)
                            .line_height(tokens::DISPLAY_LG.line_height)
                            .font(tokens::DISPLAY_LG.font)
                            .color(tokens::INK_PRIMARY),
                        actions,
                    ]
                    .spacing(tokens::SPACE_6)
                    .align_x(Alignment::Center),
                )
                .width(Fill)
                .height(Fill)
                .center_x(Fill)
                .center_y(Fill)
                .into();
            }

            return container(
                text("Empty")
                    .size(tokens::HEADLINE_MD.size)
                    .line_height(tokens::HEADLINE_MD.line_height)
                    .font(tokens::HEADLINE_MD.font)
                    .color(tokens::INK_MUTED),
            )
            .width(Fill)
            .height(Fill)
            .center_x(Fill)
            .center_y(Fill)
            .into();
        }

        let show_account_tag = self.mailbox.scope == MailboxScope::AllMailboxes;
        let interactions_enabled =
            self.modal.is_none() && self.mailbox.floating_menu.is_none() && !self.shutting_down;
        let triage_btn_size = icon_btn_size.min(tokens::THREAD_ROW_HEIGHT - tokens::SPACE_2);
        let stride = tokens::THREAD_ROW_STRIDE;
        let top_spacer_px = (self.mailbox.page.offset as f32) * stride;
        let rendered_end = self
            .mailbox
            .page
            .offset
            .saturating_add(self.mailbox.page.rows.len() as u64)
            .min(self.mailbox.page.total_count);
        let bottom_spacer_px =
            (self.mailbox.page.total_count.saturating_sub(rendered_end) as f32) * stride;

        let mut list_col = column![].width(Fill);
        if top_spacer_px > 0.0 {
            list_col = list_col.push(space().height(top_spacer_px));
        }

        for row_item in &self.mailbox.page.rows {
            let is_hovered = self.mailbox.hovered_thread.as_ref() == Some(&row_item.thread_id);
            let is_focused = self.mailbox.focused_thread_row.as_ref() == Some(&row_item.thread_id);
            let focused_control = if is_focused {
                self.mailbox.focused_triage_control
            } else {
                None
            };
            list_col = list_col.push(view_thread_row(ThreadRowViewState {
                item: row_item,
                active_folder: self.mailbox.folder,
                show_account_tag,
                show_triage_actions: is_hovered || is_focused,
                row_focused: is_focused,
                focused_control,
                interactions_enabled,
                button_size: triage_btn_size,
            }));
        }

        if bottom_spacer_px > 0.0 {
            list_col = list_col.push(space().height(bottom_spacer_px));
        }

        let padded_list = container(list_col).width(Fill).padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: 0.0,
            right: tokens::SPACE_4,
        });

        scrollable(padded_list)
            .id(self.mailbox.scrollable_id.clone())
            .width(Fill)
            .height(Fill)
            .direction(scrollable::Direction::Vertical(
                scrollable::Scrollbar::new()
                    .width(6.0)
                    .scroller_width(4.0)
                    .margin(0.0)
                    .spacing(4.0),
            ))
            .style(|_theme, status| quiet_scrollbar_style(status))
            .on_scroll(Message::MailboxScrolled)
            .into()
    }
}

fn compose_pill_button<'a>(height: f32) -> Element<'a, Message> {
    button(
        row![
            icons::icon(icons::IconKind::Compose, icons::ICON_SIZE_SM, tokens::ON_PRIMARY),
            text("Compose")
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(tokens::ON_PRIMARY),
        ]
        .height(Fill)
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center),
    )
    .height(height)
    .padding(Padding {
        top: 0.0,
        bottom: 0.0,
        left: tokens::SPACE_4,
        right: tokens::SPACE_4,
    })
    .style(|_theme, status| primary_pill_style(status))
    .on_press(Message::ComposeRequested)
    .into()
}

fn header_trigger_style(focused: bool, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => {
            Some(Background::Color(tokens::SURFACE_WELL))
        }
        button::Status::Active | button::Status::Disabled => None,
    };
    let (border_color, border_width) = if focused {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };
    button::Style {
        background,
        text_color: tokens::INK_PRIMARY,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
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
