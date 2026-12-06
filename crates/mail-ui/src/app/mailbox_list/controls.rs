//! Floating menu, folder/scope/scroll navigation, compose notice, and search/quick-filter handlers for `MailboxList`.

use iced::Task;
use iced::widget::operation;
use iced::widget::scrollable::{AbsoluteOffset, Viewport};
use mail_core::domain::{MailboxScope, StandardFolder, ThreadListPage};

use super::FloatingMenu;
use crate::app::modal::FocusTarget;
use crate::app::{ActiveSurface, AppState, Message, sign_in};

impl AppState {
    pub(in crate::app) fn handle_toggle_folder_dropdown(&mut self) -> Task<Message> {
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

    pub(in crate::app) fn handle_toggle_account_popover(&mut self) -> Task<Message> {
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

    pub(in crate::app) fn handle_close_floating_menu(&mut self) -> Task<Message> {
        let Some(menu) = self.mailbox.floating_menu.take() else {
            return Task::none();
        };
        self.restored_focus = Some(match menu {
            FloatingMenu::FolderDropdown { .. } => FocusTarget::FolderTrigger,
            FloatingMenu::AccountPopover { .. } => FocusTarget::AccountTrigger,
        });
        Task::none()
    }

    pub(in crate::app) fn handle_floating_menu_move(&mut self, delta: isize) -> Task<Message> {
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

    pub(in crate::app) fn handle_floating_menu_activate(&mut self) -> Task<Message> {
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

    pub(in crate::app) fn handle_select_folder(&mut self, folder: StandardFolder) -> Task<Message> {
        self.mailbox.floating_menu = None;
        self.restored_focus = Some(FocusTarget::FolderTrigger);
        let already_loaded = if folder == StandardFolder::Drafts {
            self.mailbox.draft_page_loaded
        } else {
            self.mailbox.page_loaded
        };
        if self.mailbox.folder == folder && already_loaded {
            return Task::none();
        }
        self.mailbox.folder = folder;
        self.mailbox.current_page = 0;
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.page = ThreadListPage::default();
        self.mailbox.draft_page = mail_core::domain::DraftListPage::default();
        self.mailbox.page_loaded = false;
        self.mailbox.page_loading = false;
        self.mailbox.draft_page_loaded = false;
        self.mailbox.draft_page_loading = false;
        self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
        self.mailbox.draft_page_seq = self.mailbox.draft_page_seq.wrapping_add(1);
        self.mailbox.clear_row_interactions();
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        let load_task = if folder == StandardFolder::Drafts {
            self.reload_draft_page_task()
        } else {
            self.reload_thread_page_task()
        };
        Task::batch([scroll_task, load_task])
    }

    pub(in crate::app) fn handle_select_mailbox_scope(
        &mut self,
        scope: MailboxScope,
    ) -> Task<Message> {
        self.mailbox.floating_menu = None;
        self.restored_focus = Some(FocusTarget::AccountTrigger);
        let scope = match scope {
            MailboxScope::Account(id)
                if !self.snapshot.accounts.iter().any(|a| a.account_id == id) =>
            {
                MailboxScope::AllMailboxes
            }
            other => other,
        };
        let already_loaded = if self.mailbox.folder == StandardFolder::Drafts {
            self.mailbox.draft_page_loaded
        } else {
            self.mailbox.page_loaded
        };
        if self.mailbox.scope == scope && already_loaded {
            return Task::none();
        }
        self.mailbox.scope = scope;
        self.mailbox.current_page = 0;
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.page = ThreadListPage::default();
        self.mailbox.draft_page = mail_core::domain::DraftListPage::default();
        self.mailbox.page_loaded = false;
        self.mailbox.page_loading = false;
        self.mailbox.draft_page_loaded = false;
        self.mailbox.draft_page_loading = false;
        self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
        self.mailbox.draft_page_seq = self.mailbox.draft_page_seq.wrapping_add(1);
        self.mailbox.clear_row_interactions();
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        Task::batch([scroll_task, self.reload_mailbox_data_task()])
    }

    pub(in crate::app) fn handle_mailbox_scrolled(&mut self, viewport: Viewport) -> Task<Message> {
        self.mailbox.scroll_offset_y = viewport.absolute_offset().y.max(0.0);
        let h = viewport.bounds().height;
        if h.is_finite() && h > 0.0 {
            self.mailbox.viewport_height = h;
        }
        Task::none()
    }

    pub(in crate::app) fn handle_mailbox_prev_page(&mut self) -> Task<Message> {
        if self.mailbox.current_page == 0 {
            return Task::none();
        }
        self.handle_mailbox_go_to_page(self.mailbox.current_page - 1)
    }

    pub(in crate::app) fn handle_mailbox_next_page(&mut self) -> Task<Message> {
        let total_pages = self.mailbox.active_total_pages();
        if self.mailbox.current_page.saturating_add(1) >= total_pages {
            return Task::none();
        }
        self.handle_mailbox_go_to_page(self.mailbox.current_page + 1)
    }

    pub(in crate::app) fn handle_mailbox_go_to_page(&mut self, target_page: u64) -> Task<Message> {
        if self.shutting_down || self.modal.is_some() {
            return Task::none();
        }
        let total_pages = self.mailbox.active_total_pages();
        if total_pages == 0 {
            return Task::none();
        }
        let clamped = target_page.min(total_pages - 1);
        if clamped == self.mailbox.current_page {
            return Task::none();
        }
        self.mailbox.floating_menu = None;
        self.mailbox.current_page = clamped;
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.clear_row_interactions();
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        let load_task = if self.mailbox.folder == StandardFolder::Drafts {
            self.reload_draft_page_task()
        } else {
            self.reload_thread_page_task()
        };
        Task::batch([scroll_task, load_task])
    }

    pub(in crate::app) fn handle_logo_scroll_to_top(&mut self) -> Task<Message> {
        self.mailbox.floating_menu = None;
        let was_past_first = self.mailbox.current_page > 0;
        self.mailbox.current_page = 0;
        self.mailbox.scroll_offset_y = 0.0;
        if was_past_first {
            self.mailbox.clear_row_interactions();
        }
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        let loaded_offset = if self.mailbox.folder == StandardFolder::Drafts {
            self.mailbox.draft_page.offset
        } else {
            self.mailbox.page.offset
        };
        if was_past_first || loaded_offset > 0 {
            let reload = if self.mailbox.folder == StandardFolder::Drafts {
                self.reload_draft_page_task()
            } else {
                self.reload_thread_page_task()
            };
            Task::batch([scroll_task, reload])
        } else {
            scroll_task
        }
    }

    pub(in crate::app) fn handle_open_add_account_from_mailbox(&mut self) -> Task<Message> {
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
        self.reset_sign_in(sign_in::SignInForm::new());
        self.error_banner = None;
        self.surface = ActiveSurface::SignIn;
        Task::none()
    }

    pub(in crate::app) fn handle_compose_requested(&mut self) -> Task<Message> {
        self.mailbox.floating_menu = None;
        let account_id = match &self.mailbox.scope {
            MailboxScope::Account(id) => Some(id.clone()),
            MailboxScope::AllMailboxes => None,
        };
        self.open_composer(account_id, mail_core::domain::DraftPrefill::Compose)
    }

    pub(in crate::app) fn handle_search_query_changed(&mut self, query: String) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.search_query = query;
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(in crate::app) fn handle_clear_search_query(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down || self.mailbox.search_query.is_empty() {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.search_query.clear();
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(in crate::app) fn handle_toggle_unread_filter(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.unread_only = !self.mailbox.unread_only;
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(in crate::app) fn handle_toggle_starred_filter(&mut self) -> Task<Message> {
        if self.modal.is_some() || self.shutting_down {
            return Task::none();
        }
        let was_filtered = self.mailbox.has_active_filters();
        self.mailbox.floating_menu = None;
        self.restored_focus = None;
        self.mailbox.starred_only = !self.mailbox.starred_only;
        self.reset_scroll_and_reload_page(was_filtered)
    }

    pub(in crate::app) fn handle_reset_mailbox_filters(&mut self) -> Task<Message> {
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
        self.mailbox.current_page = 0;
        self.mailbox.scroll_offset_y = 0.0;
        self.mailbox.clear_row_interactions();
        let scroll_task = operation::scroll_to(
            self.mailbox.scrollable_id.clone(),
            AbsoluteOffset { x: 0.0, y: 0.0 },
        );
        Task::batch([scroll_task, self.reload_thread_page_task()])
    }
}
