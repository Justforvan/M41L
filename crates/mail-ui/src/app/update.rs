//! `Message` dispatch table for `AppState`.

use std::sync::Arc;
use std::time::Instant;

use iced::{Task, window};

use super::{
    ActiveSurface, AppState, Message, TitleBarPressOutcome, flush_editors_and_shutdown,
    format_user_error,
};

impl AppState {
    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowOpened(id) => {
                self.window_id = Some(id);
                window::is_maximized(id).map(Message::WindowMaximizedState)
            }
            Message::WindowIdResolved(id) => {
                if self.window_id.is_none()
                    && let Some(id) = id
                {
                    self.window_id = Some(id);
                    return window::is_maximized(id).map(Message::WindowMaximizedState);
                }
                Task::none()
            }
            Message::WindowResized(size) => {
                self.window_width = size.width;
                if size.height.is_finite() && size.height > 0.0 {
                    self.mailbox.viewport_height =
                        (size.height - crate::theme::tokens::title_bar_height(size.width)).max(1.0);
                }
                if let Some(id) = self.window_id {
                    window::is_maximized(id).map(Message::WindowMaximizedState)
                } else {
                    Task::none()
                }
            }
            Message::WindowMaximizedState(maximized) => {
                self.window_maximized = maximized;
                Task::none()
            }
            Message::TitleBarPressed => match self.handle_title_bar_pressed_at(Instant::now()) {
                TitleBarPressOutcome::Drag => self.with_window_id(window::drag),
                TitleBarPressOutcome::ToggleMaximize => self.handle_title_bar_toggle_maximize(),
            },
            Message::TitleBarMinimize => self.with_window_id(|id| window::minimize(id, true)),
            Message::TitleBarToggleMaximize => self.handle_title_bar_toggle_maximize(),
            Message::TitleBarClose => {
                if let Some(id) = self.window_id {
                    self.handle_close_requested(id)
                } else {
                    self.with_window_id(|id| Task::done(Message::CloseRequested(id)))
                }
            }
            Message::TitleBarCloseHovered(hovered) => {
                self.titlebar_close_hovered = hovered;
                Task::none()
            }
            Message::WindowDragResize(direction) => {
                if self.window_maximized {
                    return Task::none();
                }
                self.with_window_id(move |id| window::drag_resize(id, direction))
            }
            Message::CloseRequested(window_id) => self.handle_close_requested(window_id),
            Message::ShutdownCompleted(window_id, result) => {
                if let Err(err) = result {
                    tracing::error!(target: "mail_ui::shutdown", "graceful_shutdown_failed={err}");
                }
                window::close(window_id)
            }
            Message::CoreControl(event) => self.handle_core_event(event),
            Message::CoreRefresh(signal) => self.handle_core_refresh(signal),
            Message::SnapshotLoaded(seq, result) => self.handle_snapshot_loaded(seq, result),
            Message::SelectPreset(kind) => {
                if !self.sign_in.connecting {
                    self.sign_in.select_preset(kind);
                    self.error_banner = None;
                }
                Task::none()
            }
            Message::EmailChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_email(val);
                }
                Task::none()
            }
            Message::PasswordChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.password = val;
                }
                Task::none()
            }
            Message::DisplayNameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.display_name = val;
                }
                Task::none()
            }
            Message::FromEmailChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.from_email = val;
                }
                Task::none()
            }
            Message::ToggleServers => {
                if !self.sign_in.connecting {
                    self.sign_in.servers_expanded = !self.sign_in.servers_expanded;
                }
                Task::none()
            }
            Message::ImapHostChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_host = val;
                }
                Task::none()
            }
            Message::ImapPortChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_port = val;
                }
                Task::none()
            }
            Message::ImapTlsModeSelected(mode) => {
                if !self.sign_in.connecting {
                    self.sign_in.imap_tls_mode = mode;
                }
                Task::none()
            }
            Message::ImapUsernameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_imap_username(val);
                }
                Task::none()
            }
            Message::SmtpHostChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_host = val;
                }
                Task::none()
            }
            Message::SmtpPortChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_port = val;
                }
                Task::none()
            }
            Message::SmtpTlsModeSelected(mode) => {
                if !self.sign_in.connecting {
                    self.sign_in.smtp_tls_mode = mode;
                }
                Task::none()
            }
            Message::SmtpUsernameChanged(val) => {
                if !self.sign_in.connecting {
                    self.sign_in.set_smtp_username(val);
                }
                Task::none()
            }
            Message::ConnectSubmitted => self.handle_connect_submitted(),
            Message::CancelSignIn => self.handle_cancel_sign_in(),
            Message::AddAccountCompleted(seq, result) => {
                self.handle_add_account_completed(seq, result)
            }
            Message::UpdateAccountCompleted(seq, result) => {
                self.handle_update_account_completed(seq, result)
            }
            Message::OnboardingProviderSelected(kind) => {
                self.handle_onboarding_provider_selected(kind)
            }
            Message::OnboardingShowProviderTiles => self.handle_onboarding_show_provider_tiles(),
            Message::OnboardingCustomHostChanged(protocol, value) => {
                self.handle_onboarding_custom_host_changed(protocol, value)
            }
            Message::OnboardingCustomPortChanged(protocol, value) => {
                self.handle_onboarding_custom_port_changed(protocol, value)
            }
            Message::OnboardingCustomTlsSelected(protocol, mode) => {
                self.handle_onboarding_custom_tls_selected(protocol, mode)
            }
            Message::OnboardingCustomUsernameChanged(protocol, value) => {
                self.handle_onboarding_custom_username_changed(protocol, value)
            }
            Message::OnboardingCustomPasswordChanged(protocol, value) => {
                self.handle_onboarding_custom_password_changed(protocol, value)
            }
            Message::OnboardingToggleAdvanced => self.handle_onboarding_toggle_advanced(),
            Message::OnboardingToggleProtocolPasswordVisibility(protocol) => {
                self.handle_onboarding_toggle_protocol_password_visibility(protocol)
            }
            Message::OnboardingEmailChanged(value) => self.handle_onboarding_email_changed(value),
            Message::OnboardingPasswordChanged(value) => {
                self.handle_onboarding_password_changed(value)
            }
            Message::OnboardingTogglePasswordVisibility => {
                self.handle_onboarding_toggle_password_visibility()
            }
            Message::OnboardingMismatchChipPressed => {
                self.handle_onboarding_mismatch_chip_pressed()
            }
            Message::OnboardingPrimaryPressed => self.handle_onboarding_primary_pressed(),
            Message::OnboardingBack => self.handle_onboarding_back(),
            Message::OnboardingEditDetails => self.handle_onboarding_edit_details(),
            Message::OnboardingOpenHelp(trigger) => self.handle_onboarding_open_help(trigger),
            Message::OnboardingCloseHelp => self.handle_onboarding_close_help(),
            Message::OnboardingCopyEmail => self.handle_onboarding_copy_email(),
            Message::OnboardingCopiedTimeout => self.handle_onboarding_copied_timeout(),
            Message::OnboardingOpenExternalLink(link) => {
                self.handle_onboarding_open_external_link(link)
            }
            Message::OnboardingProtocolTested(attempt, protocol, result) => {
                self.handle_onboarding_protocol_tested(attempt, protocol, result)
            }
            Message::OnboardingSaveCompleted(attempt, result) => {
                self.handle_onboarding_save_completed(attempt, result)
            }
            Message::OnboardingInboxPressed => self.handle_onboarding_inbox_pressed(),
            Message::OpenPreferences => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.mailbox.floating_menu = None;
                self.restored_focus = None;
                if !self.snapshot.accounts.is_empty() {
                    self.surface = ActiveSurface::Preferences;
                }
                Task::none()
            }
            Message::BackToInbox => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                self.inspecting_removal = None;
                if !self.snapshot.accounts.is_empty() {
                    self.surface = ActiveSurface::MailboxList;
                    if !self.mailbox.page_loaded {
                        return self.reload_mailbox_data_task();
                    }
                }
                Task::none()
            }
            Message::OpenAddAccount => self.handle_open_add_account(),
            Message::OpenEditAccount(account_id) => self.handle_open_edit_account(account_id),
            Message::TestAccountConnection(account_id) => {
                self.handle_test_account_connection(account_id)
            }
            Message::TestAccountConnectionCompleted(account_id, seq, result) => {
                self.handle_test_account_connection_completed(account_id, seq, result)
            }
            Message::ToggleIdentities(account_id) => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                if !self.expanded_identities.remove(&account_id) {
                    self.expanded_identities.insert(account_id);
                }
                Task::none()
            }
            Message::IdentityDraftNameChanged(account_id, val) => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                let draft = self.identity_drafts.entry(account_id).or_default();
                if !draft.busy {
                    draft.display_name = val;
                }
                Task::none()
            }
            Message::IdentityDraftEmailChanged(account_id, val) => {
                if self.modal.is_some() {
                    return Task::none();
                }
                self.restored_focus = None;
                let draft = self.identity_drafts.entry(account_id).or_default();
                if !draft.busy {
                    draft.email_address = val;
                }
                Task::none()
            }
            Message::AddIdentitySubmitted(account_id) => {
                self.handle_add_identity_submitted(account_id)
            }
            Message::SetDefaultIdentity(account_id, identity_id) => {
                self.handle_set_default_identity(account_id, identity_id)
            }
            Message::DeleteIdentity(account_id, identity_id) => {
                self.handle_delete_identity(account_id, identity_id)
            }
            Message::AccountPreferenceUpdated(account_id, clear_draft, result) => {
                self.handle_account_preference_updated(account_id, clear_draft, result)
            }
            Message::RequestRemoveAccount(account_id) => {
                self.handle_request_remove_account(account_id)
            }
            Message::AccountRemovalInspected(account_id, seq, result) => {
                self.handle_account_removal_inspected(account_id, seq, result)
            }
            Message::ModalDismissed => self.handle_modal_dismissed(),
            Message::ModalFocusToggled => {
                if let Some(modal) = self.modal.as_mut()
                    && !modal.busy
                {
                    modal.focused = modal.focused.toggle();
                }
                Task::none()
            }
            Message::ModalActivateFocused => self.handle_modal_activate_focused(),
            Message::ModalConfirmed => self.handle_modal_confirmed(),
            Message::ModalScrollIgnored => Task::none(),
            Message::RemoveAccountCompleted(account_id, result) => {
                self.handle_remove_account_completed(account_id, result)
            }
            Message::ActivateRestoredFocus => self.handle_activate_restored_focus(),
            Message::ClearRestoredFocus => {
                self.restored_focus = None;
                Task::none()
            }
            Message::SurfaceFocusMove(delta) => self.handle_surface_focus_move(delta),
            Message::SurfaceActivateFocus => self.activate_surface_stop(),
            Message::SurfaceClearFocus => self.handle_surface_clear_focus(),
            Message::SurfaceEscape => self.handle_surface_escape(),
            Message::ManualSyncRequested => {
                if self.shutting_down || self.modal.is_some() || self.is_active_scope_syncing() {
                    return Task::none();
                }
                self.manual_sync_pending = true;
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move {
                        core.manual_sync(None)
                            .await
                            .map_err(|err| format_user_error(&err))
                    },
                    Message::ManualSyncCompleted,
                )
            }
            Message::ManualSyncCompleted(res) => {
                self.manual_sync_pending = false;
                if let Err(err) = res {
                    self.error_banner = Some(err);
                }
                Task::none()
            }
            Message::SelectFoldersAccount(account_id) => {
                if self.modal.is_none() {
                    self.selected_folders_account = Some(account_id);
                    self.folder_mapping_error = None;
                }
                Task::none()
            }
            Message::SetFolderMapping(account_id, standard_folder, remote_folder_name) => {
                self.handle_set_folder_mapping(account_id, standard_folder, remote_folder_name)
            }
            Message::FolderMappingUpdated(account_id, result) => {
                self.handle_folder_mapping_updated(account_id, result)
            }
            Message::SetSyncInterval(account_id, sync_interval) => {
                self.handle_set_sync_interval(account_id, sync_interval)
            }
            Message::SyncIntervalUpdated(account_id, result) => {
                self.handle_sync_interval_updated(account_id, result)
            }
            Message::SetNotificationsEnabled(account_id, enabled) => {
                self.handle_set_notifications_enabled(account_id, enabled)
            }
            Message::NotificationsEnabledUpdated(account_id, enabled, result) => {
                self.handle_notifications_enabled_updated(account_id, enabled, result)
            }
            Message::SetGlobalNotificationsEnabled(enabled) => {
                self.handle_set_global_notifications_enabled(enabled)
            }
            Message::GlobalNotificationsEnabledUpdated(result) => {
                self.handle_global_notifications_enabled_updated(result)
            }
            Message::ToggleFolderDropdown => self.handle_toggle_folder_dropdown(),
            Message::ToggleAccountPopover => self.handle_toggle_account_popover(),
            Message::CloseFloatingMenu => self.handle_close_floating_menu(),
            Message::FloatingMenuMove(delta) => self.handle_floating_menu_move(delta),
            Message::FloatingMenuActivate => self.handle_floating_menu_activate(),
            Message::SelectFolder(folder) => self.handle_select_folder(folder),
            Message::SelectMailboxScope(scope) => self.handle_select_mailbox_scope(scope),
            Message::AccountPopoverAddAccount => self.handle_open_add_account_from_mailbox(),
            Message::MailboxScrolled(viewport) => self.handle_mailbox_scrolled(viewport),
            Message::MailboxPrevPage => self.handle_mailbox_prev_page(),
            Message::MailboxNextPage => self.handle_mailbox_next_page(),
            Message::MailboxGoToPage(page) => self.handle_mailbox_go_to_page(page),
            Message::LogoScrollToTop => self.handle_logo_scroll_to_top(),
            Message::ComposeRequested => self.handle_compose_requested(),
            Message::ComposerStaleDiscardFinished => Task::none(),
            Message::ActivateDraft(draft_id) => self.handle_activate_draft_row(draft_id),
            Message::ComposerBodyAction(action) => self.handle_composer_body_action(action),
            Message::ComposerFieldChanged(field, value) => {
                self.handle_composer_field_changed(field, value)
            }
            Message::ComposerIdentitySelected(identity_id) => {
                self.handle_composer_identity_selected(identity_id)
            }
            Message::ComposerToggleCc => self.handle_composer_toggle_cc(),
            Message::ComposerToggleBcc => self.handle_composer_toggle_bcc(),
            Message::ComposerFocusMove(delta) => self.handle_composer_focus_move(delta),
            Message::ComposerActivateFocus => self.handle_composer_activate_focus(),
            Message::ComposerClearFocus => self.handle_composer_clear_focus(),
            Message::ComposerAutoSaveDue(draft_id, seq) => {
                self.handle_composer_auto_save_due(draft_id, seq)
            }
            Message::ComposerDraftCreated(draft_id, result) => {
                self.handle_composer_draft_created(draft_id, result)
            }
            Message::ComposerDraftLoaded(draft_id, result) => {
                self.handle_composer_draft_loaded(draft_id, result)
            }
            Message::ComposerSaved(draft_id, seq, result) => {
                self.handle_composer_saved(draft_id, seq, result)
            }
            Message::ComposerBack => self.handle_composer_back(),
            Message::ComposerDiscardRequested => self.handle_composer_discard(),
            Message::ComposerDiscarded(draft_id, exit, result) => {
                self.handle_composer_discarded(draft_id, exit, result)
            }
            Message::ComposerSend => self.handle_composer_send(),
            Message::ComposerSent(draft_id, result) => self.handle_composer_sent(draft_id, result),
            Message::ComposerAttachRequested => self.handle_composer_attach_requested(),
            Message::ComposerAttachmentPicked(draft_id, seq, path) => {
                self.handle_composer_attachment_picked(draft_id, seq, path)
            }
            Message::ComposerAttachmentAdded(draft_id, seq, result) => {
                self.handle_composer_attachment_added(draft_id, seq, result)
            }
            Message::ComposerRemoveAttachment(attachment_id) => {
                self.handle_composer_remove_attachment(attachment_id)
            }
            Message::ComposerAttachmentRemoved(draft_id, seq, attachment_id, result) => {
                self.handle_composer_attachment_removed(draft_id, seq, attachment_id, result)
            }
            Message::RetryOutboxRequested(outbox_id) => {
                self.handle_retry_outbox_requested(outbox_id)
            }
            Message::RetryOutboxCompleted(outbox_id, result) => {
                self.handle_retry_outbox_completed(outbox_id, result)
            }
            Message::EditOutboxRequested(outbox_id) => self.handle_edit_outbox_requested(outbox_id),
            Message::EditOutboxCompleted(outbox_id, result) => {
                self.handle_edit_outbox_completed(outbox_id, result)
            }
            Message::DiscardOutboxRequested(outbox_id) => {
                self.handle_discard_outbox_requested(outbox_id)
            }
            Message::DiscardOutboxCompleted(outbox_id, result) => {
                self.handle_discard_outbox_completed(outbox_id, result)
            }
            Message::DraftPageLoaded(seq, result) => self.handle_draft_page_loaded(seq, result),
            Message::DiscardDraftRequested(draft_id) => {
                self.handle_discard_draft_requested(draft_id)
            }
            Message::DraftDiscarded(draft_id, result) => {
                self.handle_draft_discarded(draft_id, result)
            }
            Message::ThreadPageLoaded(seq, result) => self.handle_thread_page_loaded(seq, result),
            Message::MailboxCountsLoaded(seq, result) => {
                self.handle_mailbox_counts_loaded(seq, result)
            }
            Message::ThreadRowHovered(thread_id) => self.handle_thread_row_hovered(thread_id),
            Message::ThreadRowHoverExited(thread_id) => {
                self.handle_thread_row_hover_exited(thread_id)
            }
            Message::MailboxFocusRowMove(delta) => self.handle_mailbox_focus_row_move(delta),
            Message::MailboxFocusTriageMove(delta) => self.handle_mailbox_focus_triage_move(delta),
            Message::MailboxActivateFocusedTriage => self.handle_mailbox_activate_focused_triage(),
            Message::MailboxClearRowFocus => self.handle_mailbox_clear_row_focus(),
            Message::ThreadTriageRequested(account_id, thread_id, action) => {
                self.handle_thread_triage_requested(account_id, thread_id, action)
            }
            Message::ThreadTriageCompleted(result) => self.handle_thread_triage_completed(result),
            Message::RequestExpungeFromTrash {
                account_id,
                thread_id,
                subject,
            } => self.handle_request_expunge_from_trash(account_id, thread_id, subject),
            Message::ExpungeFromTrashCompleted(thread_id, result) => {
                self.handle_expunge_from_trash_completed(thread_id, result)
            }
            Message::SearchQueryChanged(query) => self.handle_search_query_changed(query),
            Message::ClearSearchQuery => self.handle_clear_search_query(),
            Message::ToggleUnreadFilter => self.handle_toggle_unread_filter(),
            Message::ToggleStarredFilter => self.handle_toggle_starred_filter(),
            Message::ResetMailboxFilters => self.handle_reset_mailbox_filters(),
            Message::OpenThread {
                account_id,
                thread_id,
            } => self.handle_open_thread(account_id, thread_id, self.mailbox.folder, false),
            Message::BackFromMessageView => self.handle_back_from_message_view(),
            Message::ThreadDetailLoaded(seq, result) => {
                self.handle_thread_detail_loaded(seq, result)
            }
            Message::DeepLinkThreadResolved(seq, thread_id, result) => {
                self.handle_deep_link_thread_resolved(seq, thread_id, result)
            }
            Message::QuickReplyBodyAction(action) => self.handle_quick_reply_body_action(action),
            Message::QuickReplyAutoSaveDue(draft_id, seq) => {
                self.handle_quick_reply_auto_save_due(draft_id, seq)
            }
            Message::QuickReplyDraftCreated(seq, minted_id, result) => {
                self.handle_quick_reply_draft_created(seq, minted_id, result)
            }
            Message::QuickReplyStaleDiscardFinished => Task::none(),
            Message::QuickReplyDraftLoaded(seq, draft_id, result) => {
                self.handle_quick_reply_draft_loaded(seq, draft_id, result)
            }
            Message::QuickReplySaved(draft_id, seq, result) => {
                self.handle_quick_reply_saved(draft_id, seq, result)
            }
            Message::QuickReplySend => self.handle_quick_reply_send(),
            Message::QuickReplySent(draft_id, result) => {
                self.handle_quick_reply_sent(draft_id, result)
            }
            Message::QuickReplyExpand => self.handle_quick_reply_expand(),
            Message::QuickReplyExpanded(draft_id, result) => {
                self.handle_quick_reply_expanded(draft_id, result)
            }
            Message::QuickReplyOrphanPromoted(draft_id, result) => {
                self.handle_quick_reply_orphan_promoted(draft_id, result)
            }
            Message::QuickReplyDiscarded(draft_id, result) => {
                self.handle_quick_reply_discarded(draft_id, result)
            }
            Message::QuickReplyFocusMove(delta) => self.handle_quick_reply_focus_move(delta),
            Message::QuickReplyActivateFocus => self.handle_quick_reply_activate_focus(),
            Message::QuickReplyClearFocus => self.handle_quick_reply_clear_focus(),
            Message::FetchMessageBody {
                account_id,
                message_id,
            } => self.handle_fetch_message_body(account_id, message_id),
            Message::BodyFetched(seq, message_id, result) => {
                self.handle_message_body_fetched(seq, message_id, result)
            }
            Message::ReadingViewTriageRequested(action) => {
                self.handle_message_view_triage_requested(action)
            }
            Message::ReadingViewTriageCompleted(result) => {
                self.handle_message_view_triage_completed(result)
            }
            Message::ReplyFromMessageView => self.handle_reply_from_message_view(false),
            Message::ReplyAllFromMessageView => self.handle_reply_from_message_view(true),
            Message::ForwardFromMessageView => self.handle_forward_from_message_view(),
            Message::HtmlSessionPrepared(seq, message_id, result) => {
                self.handle_html_session_prepared(seq, message_id, result)
            }
            Message::OpenHyperlink(raw_url) => self.handle_open_hyperlink(raw_url),
            Message::LoadRemoteImages(message_id) => self.handle_load_remote_images(message_id),
            Message::RemoteImagesLoaded(seq, message_id, result) => {
                self.handle_remote_images_loaded(seq, message_id, result)
            }
            Message::TogglePlainTextMode => self.handle_toggle_plain_text_mode(),
            Message::OpenInBrowser => self.handle_open_in_browser(),
            Message::BrowserFallbackExported(seq, result) => {
                self.handle_browser_fallback_exported(seq, result)
            }
            Message::DismissBrowserFallbackNotice => self.handle_dismiss_browser_fallback_notice(),
            Message::OpenAttachment {
                account_id,
                message_id,
                attachment_id,
            } => self.handle_open_attachment(account_id, message_id, attachment_id),
            Message::AttachmentOpened(seq, attachment_id, result) => {
                self.handle_attachment_opened(seq, attachment_id, result)
            }
            Message::SaveAttachmentRequested {
                account_id,
                message_id,
                attachment_id,
                sanitized_name,
            } => self.handle_save_attachment_requested(
                account_id,
                message_id,
                attachment_id,
                sanitized_name,
            ),
            Message::SaveAttachmentDestinationChosen {
                seq,
                account_id,
                message_id,
                attachment_id,
                destination,
            } => self.handle_save_attachment_destination_chosen(
                seq,
                account_id,
                message_id,
                attachment_id,
                destination,
            ),
            Message::AttachmentSaved(seq, attachment_id, result) => {
                self.handle_attachment_saved(seq, attachment_id, result)
            }
        }
    }

    fn handle_close_requested(&mut self, window_id: window::Id) -> Task<Message> {
        if self.shutting_down {
            return Task::none();
        }
        self.shutting_down = true;
        let (composer_plan, quick_reply_plan) = self.editor_close_plans();
        let core = Arc::clone(&self.core);
        Task::perform(
            flush_editors_and_shutdown(core, composer_plan, quick_reply_plan),
            move |res| Message::ShutdownCompleted(window_id, res),
        )
    }

    pub(super) fn with_window_id<F>(&self, op: F) -> Task<Message>
    where
        F: Fn(window::Id) -> Task<Message> + Send + 'static,
    {
        if let Some(id) = self.window_id {
            op(id)
        } else {
            window::oldest().then(move |id| id.map_or_else(Task::none, &op))
        }
    }

    fn handle_title_bar_toggle_maximize(&mut self) -> Task<Message> {
        self.with_window_id(|id| {
            window::toggle_maximize(id)
                .chain(window::is_maximized(id).map(Message::WindowMaximizedState))
        })
    }
}
