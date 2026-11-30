//! MVU application state, `CoreHandle` event subscriptions, Light Calm shell, and shutdown hook.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use iced::futures::{SinkExt, Stream};
use iced::widget::{Svg, column, container, row, rule, space, svg, text};
use iced::{Alignment, Background, Border, Element, Fill, Padding, Size, Subscription, Task, Theme, stream, window};

use mail_core::domain::AppSnapshot;
use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};

use crate::theme::{icons, tokens};

/// Top-level single-canvas surfaces in the Story 1.1 shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActiveSurface {
    SignIn,
    MailboxList,
}

/// Root Iced MVU application state.
pub struct AppState {
    core: Arc<CoreHandle>,
    snapshot: AppSnapshot,
    surface: ActiveSurface,
    error_banner: Option<String>,
    shutting_down: bool,
    window_width: f32,
}

/// Messages driving `AppState` transitions.
#[derive(Debug, Clone)]
pub enum Message {
    WindowResized(Size),
    CloseRequested(window::Id),
    ShutdownCompleted(window::Id, Result<(), String>),
    CoreControl(CoreEvent),
    CoreRefresh(RefreshSignal),
    SnapshotLoaded(Result<AppSnapshot, String>),
}

impl AppState {
    /// Initializes `AppState` directly from the pre-loaded `CoreHandle` and initial SQLite snapshot.
    pub fn new(core: Arc<CoreHandle>, snapshot: AppSnapshot) -> (Self, Task<Message>) {
        let surface = if snapshot.accounts.is_empty() {
            ActiveSurface::SignIn
        } else {
            ActiveSurface::MailboxList
        };
        (
            Self {
                core,
                snapshot,
                surface,
                error_banner: None,
                shutting_down: false,
                window_width: tokens::DEFAULT_WINDOW_WIDTH,
            },
            Task::none(),
        )
    }

    pub fn title(&self) -> String {
        String::from("m41 mail")
    }

    pub fn theme(&self) -> Theme {
        tokens::light_calm_theme()
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::WindowResized(size) => {
                self.window_width = size.width;
                Task::none()
            }
            Message::CloseRequested(window_id) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.shutting_down = true;
                let core = Arc::clone(&self.core);
                Task::perform(shutdown_core(core), move |res| {
                    Message::ShutdownCompleted(window_id, res)
                })
            }
            Message::ShutdownCompleted(window_id, result) => {
                if let Err(err) = result {
                    tracing::error!(target: "mail_ui::shutdown", "graceful_shutdown_failed={err}");
                }
                window::close(window_id)
            }
            Message::CoreControl(CoreEvent::SnapshotReady)
            | Message::CoreRefresh(RefreshSignal::SnapshotChanged) => {
                if self.shutting_down {
                    return Task::none();
                }
                let core = Arc::clone(&self.core);
                Task::perform(
                    async move { core.snapshot().await.map_err(|err| err.to_string()) },
                    Message::SnapshotLoaded,
                )
            }
            Message::SnapshotLoaded(Ok(snapshot)) => {
                if self.shutting_down {
                    return Task::none();
                }
                self.surface = if snapshot.accounts.is_empty() {
                    ActiveSurface::SignIn
                } else {
                    ActiveSurface::MailboxList
                };
                self.snapshot = snapshot;
                self.error_banner = None;
                Task::none()
            }
            Message::SnapshotLoaded(Err(err)) => {
                if self.shutting_down {
                    return Task::none();
                }
                tracing::error!(target: "mail_ui::snapshot", "snapshot_reload_failed={err}");
                self.error_banner = Some(String::from("Storage read failed"));
                Task::none()
            }
        }
    }

    pub fn subscription(&self) -> Subscription<Message> {
        Subscription::batch([
            window::close_requests().map(Message::CloseRequested),
            window::resize_events().map(|(_id, size)| Message::WindowResized(size)),
            Subscription::run_with(CoreSubKey(Arc::clone(&self.core)), core_event_stream),
        ])
    }

    pub fn view(&self) -> Element<'_, Message> {
        let content = match self.surface {
            ActiveSurface::SignIn => self.view_sign_in(),
            ActiveSurface::MailboxList => self.view_mailbox_list(),
        };

        container(content)
            .width(Fill)
            .height(Fill)
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::CANVAS)),
                text_color: Some(tokens::INK_PRIMARY),
                ..container::Style::default()
            })
            .into()
    }

    fn view_sign_in(&self) -> Element<'_, Message> {
        let logo = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_AUTH_WIDTH)
            .height(tokens::LOGO_AUTH_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let mut stack = column![
            row![logo].align_y(Alignment::Center),
            text("Sign in")
                .size(tokens::HEADLINE_MD.size)
                .line_height(tokens::HEADLINE_MD.line_height)
                .font(tokens::HEADLINE_MD.font)
                .color(tokens::INK_PRIMARY),
            rule::horizontal(tokens::HAIRLINE_WIDTH).style(|_theme| rule::Style {
                color: tokens::BORDER_HAIRLINE,
                radius: tokens::RADIUS_NONE.into(),
                fill_mode: rule::FillMode::Full,
                snap: true,
            }),
        ]
        .spacing(tokens::SPACE_6)
        .width(Fill)
        .max_width(tokens::CANVAS_MAX_AUTH);

        if let Some(banner) = self.view_error_banner() {
            stack = stack.push(banner);
        }

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        container(stack)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_10,
                left: gutter_x,
                right: gutter_x,
            })
            .center_x(Fill)
            .center_y(Fill)
            .into()
    }

    fn view_mailbox_list(&self) -> Element<'_, Message> {
        let logo = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_INBOX_WIDTH)
            .height(tokens::LOGO_INBOX_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let mut body = column![row![logo].align_y(Alignment::Center)].spacing(tokens::SPACE_6);

        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }

        body = body
            .push(space().height(Fill))
            .push(
                container(
                    text("All Clear")
                        .size(tokens::DISPLAY_LG.size)
                        .line_height(tokens::DISPLAY_LG.line_height)
                        .font(tokens::DISPLAY_LG.font)
                        .color(tokens::INK_PRIMARY),
                )
                .center_x(Fill),
            )
            .push(space().height(Fill))
            .width(Fill)
            .height(Fill);

        container(body)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_12,
                left: gutter_x,
                right: gutter_x,
            })
            .into()
    }

    fn view_error_banner(&self) -> Option<Element<'_, Message>> {
        let error_text = self.error_banner.as_ref()?;
        Some(
            container(
                row![
                    icons::icon(icons::IconKind::Alert, icons::ICON_SIZE, tokens::DANGER),
                    text(error_text)
                        .size(tokens::BODY_MD.size)
                        .line_height(tokens::BODY_MD.line_height)
                        .font(tokens::BODY_MD.font)
                        .color(tokens::DANGER),
                ]
                .spacing(tokens::SPACE_2)
                .align_y(Alignment::Center),
            )
            .width(Fill)
            .padding(Padding {
                top: tokens::SPACE_3,
                bottom: tokens::SPACE_3,
                left: tokens::SPACE_4,
                right: tokens::SPACE_4,
            })
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::DANGER_SOFT)),
                border: Border {
                    color: tokens::DANGER,
                    width: tokens::HAIRLINE_WIDTH,
                    radius: tokens::RADIUS_MD.into(),
                },
                ..container::Style::default()
            })
            .into(),
        )
    }
}

async fn shutdown_core(core: Arc<CoreHandle>) -> Result<(), String> {
    core.shutdown().await.map_err(|err| err.to_string())
}

struct CoreSubKey(Arc<CoreHandle>);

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

fn core_event_stream(key: &CoreSubKey) -> impl Stream<Item = Message> + use<> {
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

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use iced::futures::StreamExt;
    use iced_runtime::{Action, task, window as runtime_window};
    use mail_core::domain::{
        AccountId, AccountSummary, AppSettings, AppSnapshot, EnvelopeFromMode, ProviderKind,
        SyncInterval, TlsMode,
    };
    use mail_core::service::{CoreEvent, CoreHandle, RefreshSignal};
    use mail_core::storage_paths::AppPaths;

    use super::{ActiveSurface, AppState, CoreSubKey, Message, core_event_stream};

    async fn drive_single_task(task_val: iced::Task<Message>) -> Action<Message> {
        let mut stream = task::into_stream(task_val).expect("task must produce stream");
        stream.next().await.expect("task stream must yield action")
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
        }
    }

    #[tokio::test]
    async fn app_state_selects_sign_in_when_empty_and_mailbox_when_account_present() {
        let root = std::env::temp_dir().join(format!("m41l-app-test-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let core = Arc::new(CoreHandle::boot(paths.clone()).await.expect("boot core"));
        let snapshot = core.snapshot().await.expect("snapshot");

        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);
        assert_eq!(state.surface, ActiveSurface::SignIn);
        assert!(state.view_error_banner().is_none());

        let _ = state.update(Message::SnapshotLoaded(Ok(AppSnapshot {
            settings: AppSettings {
                global_notifications_enabled: true,
                default_account_id: None,
                updated_at_ms: 1,
            },
            accounts: vec![dummy_account()],
        })));
        assert_eq!(state.surface, ActiveSurface::MailboxList);

        let _ = state.update(Message::WindowResized(iced::Size::new(720.0, 540.0)));
        assert_eq!(state.window_width, 720.0);

        let _ = state.update(Message::SnapshotLoaded(Err(String::from("io error"))));
        assert_eq!(state.error_banner.as_deref(), Some("Storage read failed"));
        assert!(state.view_error_banner().is_some());

        std::fs::write(paths.tmp_dir().join("pending.tmp"), b"x").expect("write tmp");
        let win_id = iced::window::Id::unique();
        let close_req_task = state.update(Message::CloseRequested(win_id));
        assert!(state.shutting_down);
        assert_eq!(close_req_task.units(), 1);

        // Events arriving after CloseRequested must not schedule new snapshot queries.
        assert_eq!(
            state.update(Message::CoreControl(CoreEvent::SnapshotReady)).units(),
            0
        );
        assert_eq!(
            state
                .update(Message::CoreRefresh(RefreshSignal::SnapshotChanged))
                .units(),
            0
        );
        assert_eq!(state.update(Message::CloseRequested(win_id)).units(), 0);
        assert_eq!(
            state
                .update(Message::SnapshotLoaded(Err(String::from("ignored"))))
                .units(),
            0
        );

        let shutdown_msg = match drive_single_task(close_req_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected ShutdownCompleted output, got {other:?}"),
        };
        assert!(matches!(
            shutdown_msg,
            Message::ShutdownCompleted(id, Ok(())) if id == win_id
        ));
        assert!(!paths.tmp_dir().join("pending.tmp").exists());

        let close_window_task = state.update(shutdown_msg);
        assert_eq!(close_window_task.units(), 1);
        match drive_single_task(close_window_task).await {
            Action::Window(runtime_window::Action::Close(id)) => assert_eq!(id, win_id),
            other => panic!("expected window close action, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn core_event_stream_delivers_control_refresh_and_lagged_coalescing() {
        let root = std::env::temp_dir().join(format!("m41l-app-stream-{}", AccountId::new_v7()));
        let paths = AppPaths::from_root(root.join("m41-mail"));
        let core = Arc::new(CoreHandle::boot(paths).await.expect("boot core"));
        let snapshot = core.snapshot().await.expect("snapshot");
        let (mut state, _) = AppState::new(Arc::clone(&core), snapshot);

        let mut event_stream = Box::pin(core_event_stream(&CoreSubKey(Arc::clone(&core))));

        let first = event_stream.next().await.expect("initial control event");
        assert!(matches!(first, Message::CoreControl(CoreEvent::SnapshotReady)));
        let reload_task = state.update(first);
        let loaded_msg = match drive_single_task(reload_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded output, got {other:?}"),
        };
        assert!(matches!(loaded_msg, Message::SnapshotLoaded(Ok(_))));
        let _ = state.update(loaded_msg);

        core.notify_refresh(RefreshSignal::SnapshotChanged);
        let second = event_stream.next().await.expect("refresh event");
        assert!(matches!(second, Message::CoreRefresh(RefreshSignal::SnapshotChanged)));
        let refresh_task = state.update(second);
        let refresh_loaded = match drive_single_task(refresh_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded output, got {other:?}"),
        };
        assert!(matches!(refresh_loaded, Message::SnapshotLoaded(Ok(_))));

        // Overflow the 64-slot broadcast channel to force RecvError::Lagged coalescing.
        for _ in 0..80 {
            core.notify_refresh(RefreshSignal::SnapshotChanged);
        }
        let lagged = event_stream.next().await.expect("coalesced lagged refresh");
        assert!(matches!(lagged, Message::CoreRefresh(RefreshSignal::SnapshotChanged)));
        let lagged_task = state.update(lagged);
        let lagged_loaded = match drive_single_task(lagged_task).await {
            Action::Output(msg) => msg,
            other => panic!("expected SnapshotLoaded output, got {other:?}"),
        };
        assert!(matches!(lagged_loaded, Message::SnapshotLoaded(Ok(_))));

        drop(event_stream);
        core.shutdown().await.expect("shutdown");
        let _ = std::fs::remove_dir_all(&root);
    }
}
