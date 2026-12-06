//! Redacted panic formatting and hook installation.

use std::panic::PanicHookInfo;

use super::RotatingLogWriter;

/// Formats a panic payload without printing message text that could contain PII or secrets.
pub fn format_redacted_panic(info: &PanicHookInfo<'_>) -> String {
    let current = std::thread::current();
    let thread_name = current.name().unwrap_or("unnamed");
    let location = info
        .location()
        .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
        .unwrap_or_else(|| "unknown".to_string());
    format!("panic occurred thread={thread_name} location={location} payload=[REDACTED]")
}

/// Registers a panic hook that emits only thread/location metadata with redacted payload.
pub fn install_redacted_panic_hook(writer: RotatingLogWriter) {
    std::panic::set_hook(Box::new(move |info| {
        let line = format_redacted_panic(info);
        writer.write_line(&line);
    }));
}
