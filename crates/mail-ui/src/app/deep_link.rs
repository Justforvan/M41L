//! Toast/second-instance deep link resolution and careful editor flushing.

use std::sync::Arc;

use iced::{Task, window};

use mail_core::domain::{AccountId, StandardFolder, ThreadId};

use super::{AppState, Message};

impl AppState {
    /// Unminimizes and foregrounds the single existing window without navigating.
    pub(in crate::app) fn focus_primary_window(&self) -> Task<Message> {
        self.with_window_id(|id| window::minimize(id, false).chain(window::gain_focus(id)))
    }

    /// Resolves the owning Account and visible folder for a forwarded `thread_id` on the
    /// read-only pool.
    pub(in crate::app) fn resolve_deep_link_thread(
        &mut self,
        thread_id: ThreadId,
    ) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        self.deep_link_seq = self.deep_link_seq.wrapping_add(1);
        let seq = self.deep_link_seq;
        let core = Arc::clone(&self.core);
        let id_for_task = thread_id.clone();
        Task::perform(
            async move {
                core.thread_location(&id_for_task)
                    .await
                    .map_err(|err| err.to_string())
            },
            move |result| Message::DeepLinkThreadResolved(seq, thread_id, result),
        )
    }

    pub(in crate::app) fn handle_deep_link_thread_resolved(
        &mut self,
        seq: u64,
        thread_id: ThreadId,
        result: Result<Option<(AccountId, StandardFolder)>, String>,
    ) -> Task<Message> {
        if self.shutting_down || seq != self.deep_link_seq {
            return Task::none();
        }
        match result {
            Ok(Some((account_id, folder))) => {
                self.handle_deep_link_open(account_id, thread_id, folder)
            }
            Ok(None) => Task::none(),
            Err(err) => {
                tracing::warn!(target: "mail_ui::deep_link", "thread_resolve_failed={err}");
                Task::none()
            }
        }
    }

    /// Opens a deep-linked thread, flushing a dirty Composer/Quick Reply first and preserving
    /// any open modal untouched.
    pub(in crate::app) fn handle_deep_link_open(
        &mut self,
        account_id: AccountId,
        thread_id: ThreadId,
        folder: StandardFolder,
    ) -> Task<Message> {
        if self.shutting_down || self.onboarding_saving() {
            return Task::none();
        }
        self.surface_focus = None;
        if self.composer.is_some() {
            let blocked = self
                .composer
                .as_ref()
                .is_some_and(|composer| composer.sending || composer.discarding);
            if blocked {
                self.deep_link_open = None;
                return Task::none();
            }
            self.deep_link_open = Some((account_id, thread_id, folder));
            // Reuses Back's save/discard plan; completion handlers open the pending link.
            return self.handle_composer_back();
        }
        self.handle_open_thread(account_id, thread_id, folder, true)
    }

    /// Opens the pending target after a Composer save/discard completes.
    pub(in crate::app) fn open_pending_deep_link(&mut self) -> Option<Task<Message>> {
        let (account_id, thread_id, folder) = self.deep_link_open.take()?;
        Some(self.handle_open_thread(account_id, thread_id, folder, true))
    }

    /// Leaves the Composer and opens any pending deep link behind it.
    pub(in crate::app) fn leave_composer_and_open_deep_link(&mut self) -> Task<Message> {
        let leave = self.leave_composer_to_return();
        match self.open_pending_deep_link() {
            Some(open) => Task::batch([leave, open]),
            None => leave,
        }
    }
}
