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
use crate::platform::{
    ipc::{self, LaunchIntent},
    notifications,
    single_instance::{SingleInstanceError, SingleInstanceGuard},
};
use crate::theme::tokens;

static BOOT_RUNTIME: OnceLock<Arc<tokio::runtime::Runtime>> = OnceLock::new();

const APP_ICON_ICO: &[u8] = include_bytes!("../assets/m41l.ico");

/// Extracts a PNG frame of `preferred_size` (or the largest available PNG frame) from an ICO buffer.
fn extract_ico_png_frame(ico: &[u8], preferred_size: u32) -> Option<&[u8]> {
    if ico.len() < 6 {
        return None;
    }
    let reserved = u16::from_le_bytes([ico[0], ico[1]]);
    let ico_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return None;
    }

    let mut fallback: Option<(u32, &[u8])> = None;
    for idx in 0..count {
        let entry = &ico[6 + idx * 16..6 + (idx + 1) * 16];
        let width = if entry[0] == 0 { 256 } else { entry[0] as u32 };
        let height = if entry[1] == 0 { 256 } else { entry[1] as u32 };
        let bytes_len = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset.checked_add(bytes_len)?;
        let payload = ico.get(offset..end)?;
        if !payload.starts_with(b"\x89PNG\r\n\x1a\n") {
            continue;
        }
        if width == preferred_size && height == preferred_size {
            return Some(payload);
        }
        if fallback.is_none_or(|(best, _)| width > best) {
            fallback = Some((width, payload));
        }
    }
    fallback.map(|(_, payload)| payload)
}

/// Decodes the embedded multi-resolution `m41l.ico` into a runtime Iced window icon.
fn load_window_icon() -> Option<window::Icon> {
    let png = extract_ico_png_frame(APP_ICON_ICO, 64)?;
    let rgba = image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()?
        .into_rgba8();
    let (width, height) = rgba.dimensions();
    window::icon::from_rgba(rgba.into_raw(), width, height).ok()
}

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
    // Parse the toast/second-instance deep link before touching logs, paths, or SQLite.
    let cli_args: Vec<String> = std::env::args().skip(1).collect();
    let toast_activated = notifications::is_toast_activated_args(&cli_args);
    let launch_intent = ipc::launch_intent_from_args(cli_args);

    // Install ring as the sole rustls crypto provider (deny.toml bans aws-lc-rs).
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    // Redact any early boot panics before opening m41-mail.log (upgraded inside init_logging).
    std::panic::set_hook(Box::new(|info| {
        eprintln!("{}", logging::format_redacted_panic(info));
    }));

    // Lock single instance per user SID before opening rotating logs or SQLite.
    let _instance_guard = match SingleInstanceGuard::acquire() {
        Ok(guard) => guard,
        Err(SingleInstanceError::AlreadyRunning) => {
            // The primary owns SQLite; forward one frame if it is reachable and exit silently.
            if toast_activated && matches!(launch_intent, LaunchIntent::Focus) {
                notifications::forward_toast_activation_from_secondary();
            } else {
                notifications::allow_set_foreground_window();
                let _ = ipc::forward_launch_intent(&launch_intent);
            }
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

    // Register the toast identity before any notifier thread creates a toaster.
    notifications::register_aumid();

    // Keep one shared Tokio runtime across core boot and the Iced event loop.
    let runtime =
        Arc::new(tokio::runtime::Runtime::new().expect("create single tokio runtime for m41-mail"));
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

    // Primary owns the pipe listener; a secondary never reaches this point.
    let _pipe_server = match ipc::spawn_server(Arc::clone(&core)) {
        Ok(handle) => Some(handle),
        Err(err) => {
            tracing::warn!(target: "mail_ui::ipc", "pipe_server_start_failed={err}");
            None
        }
    };
    core.install_notifier(notifications::spawn_notifier(Arc::clone(&core)));
    match launch_intent {
        LaunchIntent::Focus => core.emit_focus(),
        LaunchIntent::OpenThread(thread_id) => core.emit_open_thread(thread_id),
    }

    #[cfg(target_os = "windows")]
    let platform_specific = window::settings::PlatformSpecific {
        undecorated_shadow: true,
        corner_preference: window::settings::platform::CornerPreference::Round,
        ..window::settings::PlatformSpecific::default()
    };
    #[cfg(not(target_os = "windows"))]
    let platform_specific = window::settings::PlatformSpecific::default();

    let window_settings = window::Settings {
        size: Size::new(tokens::DEFAULT_WINDOW_WIDTH, tokens::DEFAULT_WINDOW_HEIGHT),
        min_size: Some(Size::new(
            tokens::MIN_WINDOW_WIDTH,
            tokens::MIN_WINDOW_HEIGHT,
        )),
        position: window::Position::Centered,
        decorations: false,
        resizable: true,
        exit_on_close_request: false,
        icon: load_window_icon(),
        platform_specific,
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

    use super::{
        APP_ICON_ICO, BOOT_RUNTIME, SharedTokioExecutor, extract_ico_png_frame, load_window_icon,
    };

    #[test]
    fn embedded_ico_is_multi_res_transparent_brand_blue_and_loads_runtime_icon() {
        for size in [16u32, 24, 32, 48, 64, 256] {
            let png = extract_ico_png_frame(APP_ICON_ICO, size)
                .unwrap_or_else(|| panic!("missing {size}x{size} PNG frame in m41l.ico"));
            let img = image::load_from_memory_with_format(png, image::ImageFormat::Png)
                .expect("decode embedded PNG frame")
                .into_rgba8();
            assert_eq!(img.dimensions(), (size, size));

            // Corners must be fully transparent (no white opaque background box).
            for (x, y) in [(0, 0), (size - 1, 0), (0, size - 1), (size - 1, size - 1)] {
                assert_eq!(
                    img.get_pixel(x, y)[3],
                    0,
                    "corner ({x},{y}) at {size}px must be transparent"
                );
            }

            // Opaque foreground pixels must match Light Calm brand PRIMARY (#0A67E9) and span ~85-90% height.
            let mut min_y = size;
            let mut max_y = 0;
            let mut opaque_count = 0usize;
            for (x, y, px) in img.enumerate_pixels() {
                if px[3] == 255 {
                    assert_eq!(
                        (px[0], px[1], px[2]),
                        (0x0A, 0x67, 0xE9),
                        "opaque pixel at ({x},{y}) in {size}px frame must be #0A67E9"
                    );
                    opaque_count += 1;
                }
                if px[3] > 0 {
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
            assert!(
                opaque_count > 0,
                "{size}px frame has no opaque brand pixels"
            );
            if size >= 64 {
                let coverage = (max_y - min_y + 1) as f32 / size as f32;
                assert!(
                    (0.84..=0.92).contains(&coverage),
                    "expected ~85-90% vertical coverage at {size}px, got {coverage:.3}"
                );
            }
        }

        assert!(
            load_window_icon().is_some(),
            "runtime window icon must decode via from_rgba"
        );
    }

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
