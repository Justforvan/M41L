//! Size-rotating redacted logging, forced network-crate ceilings, and redacted panic hook.

mod filter;
mod panic;
mod redact;
mod writer;

#[cfg(test)]
mod tests;

use std::path::Path;

use crate::error::CoreError;

pub use self::filter::build_env_filter;
pub use self::panic::{format_redacted_panic, install_redacted_panic_hook};
pub use self::redact::{RedactingFields, SENSITIVE_FIELD_NAMES, is_sensitive_field};
pub use self::writer::{RotatingLogGuard, RotatingLogWriter};

/// Maximum bytes per log file before rotation (`5 MB`).
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum number of rotating log files retained (`m41-mail.log`, `.1`, `.2`).
pub const MAX_LOG_FILES: usize = 3;

/// Network, TLS, and credential crate targets clamped to `warn` even when `RUST_LOG=trace`.
pub const RESTRICTED_CRATE_TARGETS: [&str; 11] = [
    "async_imap",
    "imap_proto",
    "lettre",
    "reqwest",
    "hyper",
    "h2",
    "rustls",
    "tokio_rustls",
    "rustls_platform_verifier",
    "keyring_core",
    "windows_native_keyring_store",
];

/// Initializes rotating redacted logging and installs the redacted panic hook.
pub fn init_logging(logs_dir: &Path) -> Result<RotatingLogWriter, CoreError> {
    let writer = RotatingLogWriter::new(logs_dir)?;
    let rust_log = std::env::var("RUST_LOG").ok();
    let filter = build_env_filter(rust_log.as_deref());

    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_target(true)
        .with_writer(writer.clone())
        .fmt_fields(RedactingFields)
        .try_init();

    install_redacted_panic_hook(writer.clone());
    Ok(writer)
}
