//! Shared test harnesses for `mail-ui` MVU state, modal, and persistence tests.

mod accessibility;
mod composer;
mod mailbox_list;
mod message_view;
mod message_view_attachments;
mod message_view_html;
mod modal;
mod modal_trash;
mod notifications;
mod onboarding;
mod outbox;
mod preferences;
mod removal;
mod search_filters;
mod sign_in;
mod triage_ui;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use iced::futures::StreamExt;
use iced_runtime::{Action, task};
use mail_core::credentials::InMemoryCredentialStore;
use mail_core::domain::{
    AccountId, AccountSummary, EnvelopeFromMode, ProviderKind, SyncInterval, TlsMode,
};
use mail_core::error::CoreError;
use mail_core::net::{BoxFuture, ConnectionParams, ImapBackend, SmtpBackend};
use mail_core::service::CoreHandle;
use mail_core::storage_paths::AppPaths;

use super::Message;

struct MockImap {
    result: StdMutex<Result<(), CoreError>>,
    calls: AtomicUsize,
}

impl MockImap {
    fn new(res: Result<(), CoreError>) -> Self {
        Self {
            result: StdMutex::new(res),
            calls: AtomicUsize::new(0),
        }
    }

    fn set(&self, res: Result<(), CoreError>) {
        *self.result.lock().expect("lock") = res;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ImapBackend for MockImap {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let res = self.result.lock().expect("lock").clone();
        Box::pin(async move { res })
    }
}

struct MockSmtp {
    result: StdMutex<Result<(), CoreError>>,
    calls: AtomicUsize,
}

impl MockSmtp {
    fn new(res: Result<(), CoreError>) -> Self {
        Self {
            result: StdMutex::new(res),
            calls: AtomicUsize::new(0),
        }
    }

    fn set(&self, res: Result<(), CoreError>) {
        *self.result.lock().expect("lock") = res;
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl SmtpBackend for MockSmtp {
    fn verify_connection<'a>(
        &'a self,
        _params: &'a ConnectionParams,
    ) -> BoxFuture<'a, Result<(), CoreError>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let res = self.result.lock().expect("lock").clone();
        Box::pin(async move { res })
    }
}

async fn boot_test_core(
    label: &str,
    imap: Result<(), CoreError>,
    smtp: Result<(), CoreError>,
) -> (
    PathBuf,
    AppPaths,
    Arc<InMemoryCredentialStore>,
    Arc<CoreHandle>,
) {
    let (root, paths, creds, _imap, _smtp, core) =
        boot_controllable_test_core(label, imap, smtp).await;
    (root, paths, creds, core)
}

async fn boot_controllable_test_core(
    label: &str,
    imap: Result<(), CoreError>,
    smtp: Result<(), CoreError>,
) -> (
    PathBuf,
    AppPaths,
    Arc<InMemoryCredentialStore>,
    Arc<MockImap>,
    Arc<MockSmtp>,
    Arc<CoreHandle>,
) {
    let root = std::env::temp_dir().join(format!("m41l-app-{label}-{}", AccountId::new_v7()));
    let paths = AppPaths::from_root(root.join("m41-mail"));
    let creds = Arc::new(InMemoryCredentialStore::new());
    let imap_stub = Arc::new(MockImap::new(imap));
    let smtp_stub = Arc::new(MockSmtp::new(smtp));
    let core = Arc::new(
        CoreHandle::boot_with_ports(
            paths.clone(),
            creds.clone(),
            imap_stub.clone(),
            smtp_stub.clone(),
        )
        .await
        .expect("boot isolated test core"),
    );
    (root, paths, creds, imap_stub, smtp_stub, core)
}

async fn drive_single_task(task_val: iced::Task<Message>) -> Action<Message> {
    let mut stream = task::into_stream(task_val).expect("task must produce stream");
    stream.next().await.expect("task stream must yield action")
}

async fn drive_all_tasks(task_val: iced::Task<Message>) -> Vec<Message> {
    let Some(mut stream) = task::into_stream(task_val) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    while let Some(action) = stream.next().await {
        if let Action::Output(msg) = action {
            messages.push(msg);
        }
    }
    messages
}

async fn drive_task_actions(
    task_val: iced::Task<Message>,
) -> (Vec<Message>, Vec<iced_runtime::window::Action>) {
    let Some(mut stream) = task::into_stream(task_val) else {
        return (Vec::new(), Vec::new());
    };
    let mut messages = Vec::new();
    let mut window_actions = Vec::new();
    while let Some(action) = stream.next().await {
        match action {
            Action::Output(msg) => messages.push(msg),
            Action::Window(window_action) => window_actions.push(window_action),
            _ => {}
        }
    }
    (messages, window_actions)
}

async fn drive_output(task_val: iced::Task<Message>) -> Message {
    match drive_single_task(task_val).await {
        Action::Output(msg) => msg,
        other => panic!("expected Action::Output, got {other:?}"),
    }
}

fn pending_sync_account() -> AccountSummary {
    let mut account = dummy_account();
    account.initial_sync_completed = false;
    account
}

fn dummy_account() -> AccountSummary {
    AccountSummary {
        account_id: AccountId::new_v7(),
        display_name: String::from("Personal"),
        provider_kind: ProviderKind::ICloud,
        imap_host: String::from("imap.mail.me.com"),
        imap_port: 993,
        imap_tls_mode: TlsMode::ImplicitTls,
        imap_username: String::from("user"),
        smtp_host: String::from("smtp.mail.me.com"),
        smtp_port: 587,
        smtp_tls_mode: TlsMode::RequiredStartTls,
        smtp_username: String::from("user@icloud.com"),
        auto_saves_sent: true,
        envelope_from_mode: EnvelopeFromMode::SenderIdentity,
        sync_interval: SyncInterval::Minutes5,
        notifications_enabled: true,
        sender_identities: Vec::new(),
        folder_mappings: Vec::new(),
        remote_folders: Vec::new(),
        initial_sync_completed: true,
    }
}

#[test]
fn preferences_sync_and_folder_mapping_state_transitions_and_views_work() {
    use super::{ActiveSurface, AppState};
    use mail_core::service::RefreshSignal;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, core, snap) = rt.block_on(async {
        let root = std::env::temp_dir().join(format!(
            "m41l-ui-sync-test-{}",
            AccountId::new_v7().as_str()
        ));
        let paths = AppPaths::from_root(root.clone());
        let core = Arc::new(
            CoreHandle::boot_with_ports(
                paths,
                Arc::new(InMemoryCredentialStore::default()),
                Arc::new(MockImap::new(Ok(()))),
                Arc::new(MockSmtp::new(Ok(()))),
            )
            .await
            .expect("boot core"),
        );
        let snap = core.snapshot().await.expect("snap");
        (root, core, snap)
    });

    let mut acct1 = dummy_account();
    acct1.display_name = String::from("Alpha");
    acct1.remote_folders = vec![
        String::from("Sent"),
        String::from("Archive"),
        String::from("Trash"),
        String::from("Junk"),
    ];
    let mut acct2 = dummy_account();
    acct2.display_name = String::from("Beta");
    let acct1_id = acct1.account_id.clone();
    let acct2_id = acct2.account_id.clone();

    let mut snap_one = snap.clone();
    snap_one.accounts = vec![acct1.clone()];
    let (mut state, _) = AppState::new(Arc::clone(&core), snap_one);
    assert_eq!(state.surface, ActiveSurface::MailboxList);
    let _ = state.view(); // Renders MailboxList with Sync button cleanly.

    // Open Preferences with 1 account (Folders Account selector hidden) and render.
    let _ = state.update(Message::OpenPreferences);
    assert_eq!(state.surface, ActiveSurface::Preferences);
    let _ = state.view();

    // SyncStatusChanged with missing_credentials updates UI status without panicking.
    let _ = state.update(Message::CoreRefresh(RefreshSignal::SyncStatusChanged(
        mail_core::domain::SyncStatus {
            account_id: acct1_id.clone(),
            connectivity: mail_core::domain::SyncConnectivity::Offline,
            pending_ops_count: 0,
            initial_sync_completed: false,
            missing_credentials: true,
        },
    )));
    assert!(
        state
            .sync_statuses
            .get(&acct1_id)
            .is_some_and(|s| s.missing_credentials)
    );
    let _ = state.view();

    // Add 2nd account -> Folders Account selector disclosed and switchable.
    state.snapshot.accounts.push(acct2);
    let _ = state.update(Message::SelectFoldersAccount(acct2_id.clone()));
    assert_eq!(
        state
            .selected_folders_account_summary()
            .map(|a| &a.account_id),
        Some(&acct2_id)
    );
    let _ = state.view();

    // Compact window width (<= 720px) renders 2x2 Folders grid cleanly.
    let _ = state.update(Message::WindowResized(iced::Size::new(640.0, 480.0)));
    let _ = state.view();

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn app_title_is_m41l_and_frameless_titlebar_controls_and_close_routing_work() {
    use std::time::{Duration, Instant};

    use iced::window;

    use crate::app::{AppState, Message, TitleBarPressOutcome};

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (root, _paths, _creds, core) =
        rt.block_on(boot_test_core("frameless-titlebar", Ok(()), Ok(())));
    let snap = rt.block_on(core.snapshot()).expect("snap");
    let (mut state, _) = AppState::new(Arc::clone(&core), snap);

    assert_eq!(state.title(), "M41L");

    // WindowOpened captures window_id; WindowMaximizedState toggles maximized flag cleanly.
    let win_id = window::Id::unique();
    let _ = state.update(Message::WindowOpened(win_id));
    assert_eq!(state.window_id, Some(win_id));
    let _ = state.view();

    let _ = state.update(Message::WindowMaximizedState(true));
    assert!(state.window_maximized);
    let _ = state.view();
    let resize_while_max = state.update(Message::WindowDragResize(window::Direction::East));
    assert_eq!(
        resize_while_max.units(),
        0,
        "drag_resize ignored while maximized"
    );

    let _ = state.update(Message::WindowMaximizedState(false));
    assert!(!state.window_maximized);

    // Double-click detection within 350ms toggles maximize; slower clicks drag.
    let t0 = Instant::now();
    assert_eq!(
        state.handle_title_bar_pressed_at(t0),
        TitleBarPressOutcome::Drag
    );
    assert_eq!(
        state.handle_title_bar_pressed_at(t0 + Duration::from_millis(200)),
        TitleBarPressOutcome::ToggleMaximize
    );
    assert_eq!(
        state.handle_title_bar_pressed_at(t0 + Duration::from_millis(300)),
        TitleBarPressOutcome::Drag
    );
    assert_eq!(
        state.handle_title_bar_pressed_at(t0 + Duration::from_millis(750)),
        TitleBarPressOutcome::Drag
    );

    // Close hover toggles close icon contrast state cleanly.
    let _ = state.update(Message::TitleBarCloseHovered(true));
    assert!(state.titlebar_close_hovered);
    let _ = state.view();
    let _ = state.update(Message::TitleBarCloseHovered(false));
    assert!(!state.titlebar_close_hovered);

    // TitleBarClose with window_id == None falls back to window::oldest() task safely.
    state.window_id = None;
    let fallback_close = state.update(Message::TitleBarClose);
    assert!(fallback_close.units() > 0);
    assert!(!state.shutting_down);

    // TitleBarClose with known window_id MUST route through graceful CloseRequested shutdown path.
    state.window_id = Some(win_id);
    let close_task = state.update(Message::TitleBarClose);
    assert!(
        state.shutting_down,
        "TitleBarClose must initiate graceful shutdown"
    );
    assert!(close_task.units() > 0);
    let dup_close = state.update(Message::TitleBarClose);
    assert_eq!(
        dup_close.units(),
        0,
        "second TitleBarClose while shutting down is ignored"
    );

    // Sign-in edit mode connecting ("Saving...") renders cleanly without panic.
    state.shutting_down = false;
    state.surface = crate::app::ActiveSurface::SignIn;
    state.sign_in.connecting = true;
    let _ = state.view();

    rt.block_on(async { core.shutdown().await.expect("shutdown") });
    let _ = std::fs::remove_dir_all(&root);
}
