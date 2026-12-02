#![windows_subsystem = "windows"]

//! Deterministic Windows entry point and single Tokio runtime bootstrap for `m41-mail.exe`.

mod app;
mod platform;
mod theme;

use std::sync::{Arc, OnceLock};

use iced::{Size, window};
use mail_core::logging;
use mail_core::service::CoreHandle;
use mail_core::storage_paths::AppPaths;

use crate::app::AppState;
use crate::platform::single_instance::{SingleInstanceError, SingleInstanceGuard};
use crate::theme::tokens;

static BOOT_RUNTIME: OnceLock<Arc<tokio::runtime::Runtime>> = OnceLock::new();

struct SharedTokioExecutor(Arc<tokio::runtime::Runtime>);

impl iced::Executor for SharedTokioExecutor {
    fn new() -> Result<Self, iced::futures::io::Error> {
        if let Some(rt) = BOOT_RUNTIME.get() {
            Ok(Self(Arc::clone(rt)))
        } else {
            Ok(Self(Arc::new(tokio::runtime::Runtime::new()?)))
        }
    }

    fn spawn(&self, future: impl Future<Output = ()> + Send + 'static) {
        drop(self.0.spawn(future));
    }

    fn block_on<T>(&self, future: impl Future<Output = T>) -> T {
        self.0.block_on(future)
    }

    fn enter<R>(&self, f: impl FnOnce() -> R) -> R {
        let _guard = self.0.enter();
        f()
    }
}

fn main() -> iced::Result {
    // Install ring as the sole rustls crypto provider before any TLS or async work.
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Redact any early boot panics before opening m41-mail.log (upgraded inside init_logging).
    std::panic::set_hook(Box::new(|info| {
        eprintln!("{}", logging::format_redacted_panic(info));
    }));

    // Lock single instance per user SID before opening rotating logs or SQLite.
    let _instance_guard = match SingleInstanceGuard::acquire() {
        Ok(guard) => guard,
        Err(SingleInstanceError::AlreadyRunning) => {
            return Ok(());
        }
        Err(err) => {
            eprintln!("m41-mail fatal single-instance mutex error: {err}");
            std::process::exit(1);
        }
    };

    let paths = match AppPaths::resolve_default() {
        Ok(paths) => paths,
        Err(err) => {
            eprintln!("m41-mail fatal path error: {err}");
            std::process::exit(1);
        }
    };

    if let Err(err) = paths.ensure_log_dir() {
        eprintln!("m41-mail fatal log dir protection error: {err}");
        std::process::exit(1);
    }

    if let Err(err) = logging::init_logging(&paths.logs_dir()) {
        eprintln!("m41-mail fatal logging error: {err}");
        std::process::exit(1);
    }

    // Keep one shared Tokio runtime across core boot and the Iced event loop.
    let runtime = Arc::new(
        tokio::runtime::Runtime::new().expect("create single tokio runtime for m41-mail"),
    );
    let _ = BOOT_RUNTIME.set(Arc::clone(&runtime));

    let (core, snapshot) = match runtime.block_on(async {
        let core = Arc::new(CoreHandle::boot(paths).await?);
        match core.snapshot().await {
            Ok(snapshot) => Ok::<_, mail_core::error::CoreError>((core, snapshot)),
            Err(err) => {
                let _ = core.shutdown().await;
                Err(err)
            }
        }
    }) {
        Ok(pair) => pair,
        Err(err) => {
            tracing::error!(target: "mail_ui::boot", "core_boot_failed={err}");
            std::process::exit(1);
        }
    };

    let window_settings = window::Settings {
        size: Size::new(tokens::DEFAULT_WINDOW_WIDTH, tokens::DEFAULT_WINDOW_HEIGHT),
        min_size: Some(Size::new(tokens::MIN_WINDOW_WIDTH, tokens::MIN_WINDOW_HEIGHT)),
        position: window::Position::Centered,
        decorations: true,
        resizable: true,
        exit_on_close_request: false,
        ..window::Settings::default()
    };

    let core_for_shutdown = Arc::clone(&core);
    let app_res = iced::application(
        move || AppState::new(Arc::clone(&core), snapshot.clone()),
        AppState::update,
        AppState::view,
    )
    .title(AppState::title)
    .theme(AppState::theme)
    .subscription(AppState::subscription)
    .executor::<SharedTokioExecutor>()
    .default_font(tokens::FONT_SANS_REGULAR)
    .font(tokens::FONT_PLUS_JAKARTA_REGULAR)
    .font(tokens::FONT_PLUS_JAKARTA_MEDIUM)
    .font(tokens::FONT_PLUS_JAKARTA_SEMI_BOLD)
    .window(window_settings)
    .run();

    // Ensure WAL checkpoint and tmp cleanup run even if the UI loop exits without CloseRequested.
    if let Err(err) = runtime.block_on(core_for_shutdown.shutdown()) {
        tracing::error!(target: "mail_ui::shutdown", "exit_shutdown_failed={err}");
    }
    app_res
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use iced::Executor;

    use super::{BOOT_RUNTIME, SharedTokioExecutor};

    #[test]
    fn shared_tokio_executor_reuses_boot_runtime_and_runs_tasks() {
        // Before BOOT_RUNTIME is initialized, SharedTokioExecutor::new() creates a working fallback runtime.
        assert!(BOOT_RUNTIME.get().is_none());
        let fallback = SharedTokioExecutor::new().expect("fallback executor");
        assert_eq!(fallback.block_on(async { 7u32 }), 7);

        // Once BOOT_RUNTIME is initialized, SharedTokioExecutor::new() reuses that exact Arc<Runtime>.
        let boot_rt = Arc::new(tokio::runtime::Runtime::new().expect("boot runtime"));
        assert!(!Arc::ptr_eq(&fallback.0, &boot_rt));
        BOOT_RUNTIME
            .set(Arc::clone(&boot_rt))
            .expect("initialize BOOT_RUNTIME");

        let reused = SharedTokioExecutor::new().expect("reused executor");
        assert!(Arc::ptr_eq(&reused.0, &boot_rt));

        assert!(reused.enter(|| tokio::runtime::Handle::try_current().is_ok()));

        let (tx, rx) = tokio::sync::oneshot::channel();
        reused.spawn(async move {
            let _ = tx.send(42u32);
        });
        assert_eq!(
            reused.block_on(async { rx.await.expect("spawned task result") }),
            42
        );
    }
}
