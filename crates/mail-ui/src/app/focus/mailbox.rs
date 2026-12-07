//! Mailbox List stop builder.

use mail_core::domain::StandardFolder;

use super::{FocusStop, MAILBOX_SEARCH_ID, MailboxFocus, SurfaceFocus, stop, text};
use crate::app::mailbox_list::{
    MailboxListState, PageNavItem, triage_controls_for_folder, visible_page_items,
};
use crate::app::{AppState, Message};

impl AppState {
    pub(super) fn mailbox_focus_stops(&self) -> Vec<FocusStop> {
        let mut stops = Vec::new();
        stops.push(stop(
            SurfaceFocus::Mailbox(MailboxFocus::Logo),
            Message::LogoScrollToTop,
        ));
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
            if self.mailbox.folder != StandardFolder::Drafts && self.mailbox.has_active_filters() {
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

        let total_pages =
            MailboxListState::total_pages_for(self.mailbox.active_total_count()).max(1);
        let current = self.mailbox.current_page.min(total_pages - 1);
        if current > 0 {
            stops.push(stop(
                SurfaceFocus::Mailbox(MailboxFocus::PrevPage),
                Message::MailboxPrevPage,
            ));
        }
        if self.window_width >= 760.0 {
            for item in visible_page_items(current, total_pages) {
                if let PageNavItem::Page(page) = item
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
}
