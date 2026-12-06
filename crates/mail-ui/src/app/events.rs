//! `CoreHandle` event subscriptions, snapshot reconciliation, and core-event handlers for `AppState`.

use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::Duration;

use iced::event;
use iced::futures::{SinkExt, Stream};
use iced::{Subscription, Task, stream, time, window};

use mail_core::domain::{
    AccountId, AppSnapshot, DraftListPage, MailboxScope, SyncConnectivity, ThreadListPage,
};
use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};

use super::composer::map_composer_key_event;
use super::mailbox_list::{self, map_floating_menu_event, map_mailbox_row_key_event};
use super::message_view::map_quick_reply_key_event;
use super::modal::{
    ConfirmationAction, FocusTarget, map_modal_event, map_restored_focus_event,
};
use super::sign_in::{SignInForm, SignInMode};
use super::{ActiveSurface, AppState, Message};

impl AppState {
    pub(super) fn apply_account_removed(&mut self, account_id: &AccountId) {
        self.snapshot
            .accounts
            .retain(|acct| &acct.account_id != account_id);
        self.snapshot
            .outbox_items
            .retain(|item| &item.account_id != account_id);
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
            self.mailbox.current_page = 0;
            self.mailbox.scroll_offset_y = 0.0;
            self.mailbox.page = ThreadListPage::default();
            self.mailbox.draft_page = DraftListPage::default();
            self.mailbox.page_loaded = false;
            self.mailbox.page_loading = false;
            self.mailbox.draft_page_loaded = false;
            self.mailbox.draft_page_loading = false;
            self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
            self.mailbox.draft_page_seq = self.mailbox.draft_page_seq.wrapping_add(1);
        }

        if self
            .composer
            .as_ref()
            .is_some_and(|composer| &composer.account_id == account_id)
        {
            self.composer = None;
            if self.surface == ActiveSurface::Composer {
                self.surface = ActiveSurface::MailboxList;
            }
        }

        if self
            .deep_link_open
            .as_ref()
            .is_some_and(|(id, _, _)| id == account_id)
        {
            self.deep_link_open = None;
        }

        if self.surface == ActiveSurface::MessageView
            && self.message_view.account_id.as_ref() == Some(account_id)
        {
            self.message_view.clear();
            self.surface = ActiveSurface::MailboxList;
        }

        if self.snapshot.accounts.is_empty() {
            self.message_view.clear();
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

    pub(super) fn handle_core_event(&mut self, event: CoreEvent) -> Task<Message> {
        match event {
            CoreEvent::AccountUpdated(_) => {
                // RefreshSignal::SnapshotChanged handles UI reloads; AccountUpdated targets sync workers.
                Task::none()
            }
            CoreEvent::AccountRemoved(account_id) => {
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
            CoreEvent::InitialSyncCompleted(account_id) => {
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
            CoreEvent::FocusRequested => {
                if self.shutting_down {
                    return Task::none();
                }
                self.focus_primary_window()
            }
            CoreEvent::OpenThread(thread_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                Task::batch([
                    self.focus_primary_window(),
                    self.resolve_deep_link_thread(thread_id),
                ])
            }
            CoreEvent::ThreadMerged {
                surviving_thread_id,
                merged_thread_ids,
                ..
            } => {
                if self.shutting_down {
                    return Task::none();
                }
                if self
                    .modal
                    .as_ref()
                    .is_some_and(|m| merged_thread_ids.iter().any(|id| m.targets_thread(id)))
                {
                    self.modal = None;
                }
                if let Some(composer) = self.composer.as_mut()
                    && composer
                        .thread_id
                        .as_ref()
                        .is_some_and(|tid| merged_thread_ids.contains(tid))
                {
                    composer.thread_id = Some(surviving_thread_id.clone());
                }
                if self.surface == ActiveSurface::MessageView
                    && self.message_view.thread_id.as_ref().is_some_and(|tid| {
                        tid == &surviving_thread_id || merged_thread_ids.contains(tid)
                    })
                {
                    self.message_view.thread_id = Some(surviving_thread_id);
                    return self.handle_quick_reply_thread_merged();
                }
                self.reload_mailbox_data_task()
            }
            CoreEvent::SnapshotReady => {
                if self.shutting_down {
                    return Task::none();
                }
                self.reload_snapshot_task()
            }
        }
    }

    pub(super) fn handle_core_refresh(&mut self, signal: RefreshSignal) -> Task<Message> {
        match signal {
            RefreshSignal::MailboxUpdated(account_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                if self.surface == ActiveSurface::MessageView
                    && self.message_view.account_id.as_ref() == Some(&account_id)
                {
                    return Task::batch([
                        self.reload_thread_detail_task(),
                        self.reload_mailbox_data_task(),
                    ]);
                }
                self.reload_mailbox_data_task()
            }
            RefreshSignal::SnapshotChanged => {
                if self.shutting_down {
                    return Task::none();
                }
                self.reload_snapshot_task()
            }
            RefreshSignal::SyncStatusChanged(status) => {
                if !self.shutting_down {
                    let completed_now = status.initial_sync_completed;
                    let finished_cycle = status.connectivity != SyncConnectivity::Syncing;
                    let acct_id = status.account_id.clone();
                    self.sync_statuses.insert(acct_id.clone(), status);
                    if finished_cycle {
                        self.manual_sync_pending = false;
                    }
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
        }
    }

    pub(super) fn handle_snapshot_loaded(
        &mut self,
        seq: u64,
        result: Result<AppSnapshot, String>,
    ) -> Task<Message> {
        if self.shutting_down || seq < self.snapshot_seq {
            return Task::none();
        }
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(err) => {
                tracing::error!(target: "mail_ui::snapshot", "snapshot_reload_failed={err}");
                self.error_banner = Some(String::from("Storage read failed"));
                return Task::none();
            }
        };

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
            !in_sign_in_add || self.error_banner.as_deref() == Some("Storage read failed")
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
        if matches!(
            &self.restored_focus,
            Some(FocusTarget::OutboxRetryButton(id))
                if !snapshot.outbox_items.iter().any(|item| &item.outbox_id == id)
        ) {
            self.restored_focus = None;
        }
        if let Some(modal) = &self.modal
            && match &modal.action {
                ConfirmationAction::RemoveAccount { account_id, .. }
                | ConfirmationAction::ExpungeFromTrash { account_id, .. } => {
                    !live_ids.contains(account_id)
                }
                ConfirmationAction::RetryUncertainOutbox { outbox_id } => !snapshot
                    .outbox_items
                    .iter()
                    .any(|item| &item.outbox_id == outbox_id),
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
            self.mailbox.current_page = 0;
            self.mailbox.scroll_offset_y = 0.0;
            self.mailbox.page = ThreadListPage::default();
            self.mailbox.draft_page = DraftListPage::default();
            self.mailbox.page_loaded = false;
            self.mailbox.page_loading = false;
            self.mailbox.draft_page_loaded = false;
            self.mailbox.draft_page_loading = false;
            self.mailbox.page_seq = self.mailbox.page_seq.wrapping_add(1);
            self.mailbox.draft_page_seq = self.mailbox.draft_page_seq.wrapping_add(1);
        }
        self.mailbox
            .account_unread_counts
            .retain(|id, _| live_ids.contains(id));

        if self
            .composer
            .as_ref()
            .is_some_and(|composer| !live_ids.contains(&composer.account_id))
        {
            self.composer = None;
            if self.surface == ActiveSurface::Composer {
                self.surface = ActiveSurface::MailboxList;
            }
        }
        if self.surface == ActiveSurface::MessageView
            && self
                .message_view
                .account_id
                .as_ref()
                .is_some_and(|id| !live_ids.contains(id))
        {
            self.message_view.clear();
            if !snapshot.accounts.is_empty() {
                self.surface = ActiveSurface::MailboxList;
            }
        }
        if snapshot.accounts.is_empty() {
            self.message_view.clear();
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

    pub(super) fn reload_snapshot_task(&mut self) -> Task<Message> {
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
            window::open_events().map(Message::WindowOpened),
            window::close_requests().map(Message::CloseRequested),
            window::resize_events().map(|(_id, size)| Message::WindowResized(size)),
            Subscription::run_with(CoreSubKey(Arc::clone(&self.core)), core_event_stream),
        ];

        if self.has_active_loading() {
            subs.push(
                time::every(Duration::from_millis(80)).map(|_| Message::LoadingAnimationTick),
            );
        }

        if self.modal.is_some() {
            subs.push(event::listen_with(map_modal_event));
        } else if self.mailbox.floating_menu.is_some() {
            subs.push(event::listen_with(map_floating_menu_event));
        } else if self.surface == ActiveSurface::Composer && self.composer.is_some() {
            subs.push(event::listen_with(map_composer_key_event));
        } else if self.surface == ActiveSurface::MessageView
            && (self.message_view.quick_reply.draft.is_some()
                || self.message_view.quick_reply.preparing)
        {
            subs.push(event::listen_with(map_quick_reply_key_event));
        } else if self.surface == ActiveSurface::MailboxList
            && (!self.mailbox.page.rows.is_empty()
                || !self.mailbox.draft_page.rows.is_empty()
                || !self.mailbox.search_query.is_empty())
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
}

pub(super) struct CoreSubKey(pub(super) Arc<CoreHandle>);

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

pub(super) fn core_event_stream(key: &CoreSubKey) -> impl Stream<Item = Message> + use<> {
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
