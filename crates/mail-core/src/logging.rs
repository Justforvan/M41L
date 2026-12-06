//! Size-rotating redacted logging, forced network-crate ceilings, and redacted panic hook.

use std::error::Error;
use std::fmt;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing::Level;
use tracing::field::{Field, Visit};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::fmt::format::Writer;

use crate::error::CoreError;

/// Maximum bytes per log file before rotation (`5 MB`).
pub const MAX_LOG_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Maximum number of rotating log files retained (`m41-mail.log`, `.1`, `.2`).
pub const MAX_LOG_FILES: usize = 3;

const LOG_FILE_NAME: &str = "m41-mail.log";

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

/// Structured field names whose values are always replaced with `[REDACTED]`.
///
/// Keep this list in sync with the production-source audit in
/// `mail-render/tests/release_audit.rs`.
pub const SENSITIVE_FIELD_NAMES: [&str; 17] = [
    "password",
    "secret",
    "token",
    "credential",
    "subject",
    "from",
    "to",
    "cc",
    "bcc",
    "address",
    "email",
    "body",
    "text",
    "query",
    "filename",
    "path",
    "url",
];

/// Returns `true` when `name` is a denylisted structured field name.
///
/// Matching is case-insensitive and checks both the whole name and each
/// `_`/`.`/`-` separated component, so `email_address`, `smtp_password`,
/// `from_address`, and `remote_image_url` are all denied.
pub fn is_sensitive_field(name: &str) -> bool {
    let name = name.strip_prefix("r#").unwrap_or(name);
    if SENSITIVE_FIELD_NAMES
        .iter()
        .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
    {
        return true;
    }
    name.split(['_', '.', '-']).any(|component| {
        SENSITIVE_FIELD_NAMES
            .iter()
            .any(|sensitive| component.eq_ignore_ascii_case(sensitive))
    })
}

/// `FormatFields` adapter that renders denylisted values as `[REDACTED]`.
///
/// Redaction happens in the formatting pipeline, so a call site that logs
/// `subject = %value` at `RUST_LOG=trace` still cannot leak the value.
#[derive(Debug, Default, Clone, Copy)]
pub struct RedactingFields;

impl<'writer> FormatFields<'writer> for RedactingFields {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'writer>, fields: R) -> fmt::Result {
        let mut visitor = RedactingVisitor {
            writer,
            first_field: true,
            result: Ok(()),
        };
        fields.record(&mut visitor);
        visitor.result
    }
}

struct RedactingVisitor<'a> {
    writer: Writer<'a>,
    first_field: bool,
    result: fmt::Result,
}

impl RedactingVisitor<'_> {
    fn write_field(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if self.result.is_err() {
            return;
        }

        if self.first_field {
            self.first_field = false;
        } else {
            self.result = write!(self.writer, " ");
        }
        if self.result.is_err() {
            return;
        }

        let name = field.name();
        let name = name.strip_prefix("r#").unwrap_or(name);
        if is_sensitive_field(name) {
            self.result = write!(self.writer, "{name}=[REDACTED]");
        } else if name == "message" {
            self.result = write!(self.writer, "{:?}", EscapeDebug(value));
        } else {
            self.result = write!(self.writer, "{name}={:?}", EscapeDebug(value));
        }
    }
}

impl Visit for RedactingVisitor<'_> {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.write_field(field, &format_args!("{value}"));
        } else {
            self.write_field(field, &value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.write_field(field, value);
    }

    fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
        if self.result.is_err() {
            return;
        }

        let name = field.name();
        let name = name.strip_prefix("r#").unwrap_or(name);
        let mut sources = Vec::new();
        let mut next = value.source();
        while let Some(source) = next {
            sources.push(source.to_string());
            next = source.source();
        }

        if sources.is_empty() {
            self.write_field(field, &format_args!("{value}"));
        } else {
            let rendered = sources
                .iter()
                .map(|source| format!("{source:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            self.write_field(
                field,
                &format_args!("{value} {name}.sources=[{rendered}]"),
            );
        }
    }
}

/// Formats a value like `DefaultFields` while escaping terminal control sequences.
struct EscapeDebug<'a>(&'a dyn fmt::Debug);

impl fmt::Debug for EscapeDebug<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct EscapingWriter<'a, 'b>(&'a mut fmt::Formatter<'b>);

        impl fmt::Write for EscapingWriter<'_, '_> {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                for character in text.chars() {
                    match character {
                        '\x1b' => self.0.write_str("\\x1b")?,
                        '\x07' => self.0.write_str("\\x07")?,
                        '\x08' => self.0.write_str("\\x08")?,
                        '\x0c' => self.0.write_str("\\x0c")?,
                        '\x7f' => self.0.write_str("\\x7f")?,
                        '\u{80}'..='\u{9f}' => {
                            write!(self.0, "\\u{{{:x}}}", character as u32)?;
                        }
                        other => self.0.write_char(other)?,
                    }
                }
                Ok(())
            }
        }

        write!(EscapingWriter(formatter), "{:?}", self.0)
    }
}

#[derive(Debug)]
struct RotatingState {
    dir: PathBuf,
    base_name: String,
    max_bytes: u64,
    max_files: usize,
    current_size: u64,
    file: Option<File>,
}

/// Thread-safe bounded size-rotating log sink (`<= max_bytes * max_files`).
#[derive(Debug, Clone)]
pub struct RotatingLogWriter {
    state: Arc<Mutex<RotatingState>>,
}

impl RotatingLogWriter {
    /// Creates a rotating log writer in `dir` with the production `5 MB x 3` cap.
    pub fn new(dir: impl Into<PathBuf>) -> Result<Self, CoreError> {
        Self::with_limits(dir, MAX_LOG_FILE_BYTES, MAX_LOG_FILES)
    }

    /// Creates a rotating log writer with explicit byte and file count limits.
    pub fn with_limits(
        dir: impl Into<PathBuf>,
        max_bytes: u64,
        max_files: usize,
    ) -> Result<Self, CoreError> {
        let dir = dir.into();
        fs::create_dir_all(&dir).map_err(|err| CoreError::from_io("create_logs_dir", &err))?;

        let active_path = dir.join(LOG_FILE_NAME);
        let current_size = fs::metadata(&active_path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&active_path)
            .map_err(|err| CoreError::from_io("open_log_file", &err))?;

        Ok(Self {
            state: Arc::new(Mutex::new(RotatingState {
                dir,
                base_name: LOG_FILE_NAME.to_string(),
                max_bytes: max_bytes.max(128),
                max_files: max_files.max(1),
                current_size,
                file: Some(file),
            })),
        })
    }

    /// Writes a single redacted line atomically under one lock acquisition (used by the panic hook).
    pub fn write_line(&self, line: &str) {
        let mut line_bytes = Vec::with_capacity(line.len() + 1);
        line_bytes.extend_from_slice(line.as_bytes());
        line_bytes.push(b'\n');

        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let _ = guard.write_bounded(&line_bytes);
        if let Some(file) = guard.file.as_mut() {
            let _ = file.flush();
        }
    }

    /// Returns the path to the active log file.
    pub fn active_log_path(&self) -> PathBuf {
        let guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.dir.join(&guard.base_name)
    }
}

/// Guard implementing `std::io::Write` for `tracing_subscriber`.
pub struct RotatingLogGuard {
    state: Arc<Mutex<RotatingState>>,
}

impl<'a> MakeWriter<'a> for RotatingLogWriter {
    type Writer = RotatingLogGuard;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingLogGuard {
            state: Arc::clone(&self.state),
        }
    }
}

impl Write for RotatingLogGuard {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Recover from poisoned mutex so panic diagnostics still land on disk.
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Err(_err) = guard.write_bounded(buf) {
            // Never panic or propagate fatal errors from diagnostic log sinks.
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut guard = match self.state.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(file) = guard.file.as_mut() {
            let _ = file.flush();
        }
        Ok(())
    }
}

impl RotatingState {
    fn write_bounded(&mut self, buf: &[u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let max_bytes = self.max_bytes as usize;
        let payload = if buf.len() > max_bytes {
            let mut end = max_bytes;
            while end > 0 && (buf[end] & 0xC0) == 0x80 {
                end -= 1;
            }
            if end == 0 { &buf[..max_bytes] } else { &buf[..end] }
        } else {
            buf
        };

        if self.current_size > 0 && self.current_size.saturating_add(payload.len() as u64) > self.max_bytes {
            self.rotate()?;
        }

        if self.file.is_none() {
            let active = self.dir.join(&self.base_name);
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(active)?,
            );
        }

        if let Some(file) = self.file.as_mut() {
            file.write_all(payload)?;
            self.current_size = self.current_size.saturating_add(payload.len() as u64);
        }
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        if let Some(mut file) = self.file.take() {
            let _ = file.flush();
        }

        if self.max_files <= 1 {
            let active = self.dir.join(&self.base_name);
            self.file = Some(
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(active)?,
            );
            self.current_size = 0;
            return Ok(());
        }

        // Propagate remove/rename errors before opening active with `truncate(true)` so locked backups never wipe active logs.
        let oldest = self.backup_path(self.max_files - 1);
        if oldest.exists() {
            fs::remove_file(&oldest)?;
        }

        for idx in (1..self.max_files - 1).rev() {
            let src = self.backup_path(idx);
            let dst = self.backup_path(idx + 1);
            if src.exists() {
                fs::rename(&src, &dst)?;
            }
        }

        let active = self.dir.join(&self.base_name);
        if active.exists() {
            let first_backup = self.backup_path(1);
            fs::rename(&active, &first_backup)?;
        }
        // Active log was moved away; reset size before reopening so an open error cannot cause repeated rotations.
        self.current_size = 0;

        self.file = Some(
            OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(active)?,
        );
        Ok(())
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.{index}", self.base_name))
    }
}

/// Builds an `EnvFilter` that clamps network and TLS crate targets at `warn`.
pub fn build_env_filter(rust_log: Option<&str>) -> EnvFilter {
    let mut kept_parts: Vec<String> = Vec::new();
    let mut exact_restricted_set = [false; RESTRICTED_CRATE_TARGETS.len()];
    let raw = rust_log.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("info");

    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // Drop span/field directives (`[span]=trace`) so dynamic scopes cannot elevate restricted crates.
        if part.contains('[') {
            continue;
        }
        if let Some((clamped, exact_idx)) = clamp_restricted_directive(part) {
            if let Some(idx) = exact_idx {
                exact_restricted_set[idx] = true;
            }
            kept_parts.push(clamped);
        } else {
            kept_parts.push(part.to_string());
        }
    }

    if kept_parts.is_empty() {
        kept_parts.push(String::from("info"));
    }

    for (idx, target) in RESTRICTED_CRATE_TARGETS.iter().enumerate() {
        if !exact_restricted_set[idx] {
            kept_parts.push(format!("{target}=warn"));
        }
    }

    EnvFilter::try_new(kept_parts.join(",")).unwrap_or_else(|_| {
        let fallback = RESTRICTED_CRATE_TARGETS
            .iter()
            .map(|t| format!("{t}=warn"))
            .collect::<Vec<_>>()
            .join(",");
        EnvFilter::new(format!("info,{fallback}"))
    })
}

fn clamp_restricted_directive(directive: &str) -> Option<(String, Option<usize>)> {
    let (target_part, level_part) = match directive.split_once('=') {
        Some((t, l)) => (t.trim(), Some(l.trim())),
        None => (directive.trim(), None),
    };

    let base_target = target_part.split(':').next().unwrap_or(target_part);
    let target_idx = RESTRICTED_CRATE_TARGETS
        .iter()
        .position(|restricted| base_target == *restricted)?;

    let clamped_level = match level_part {
        Some(raw) if raw.eq_ignore_ascii_case("off") => "off",
        Some(raw) => match raw.parse::<Level>() {
            Ok(level) if level < Level::WARN => raw,
            _ => "warn",
        },
        None => "warn",
    };

    let exact_idx = (target_part == base_target).then_some(target_idx);
    Some((format!("{target_part}={clamped_level}"), exact_idx))
}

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

/// Registers a panic hook that emits only thread/location metadata with redacted payload.
pub fn install_redacted_panic_hook(writer: RotatingLogWriter) {
    std::panic::set_hook(Box::new(move |info| {
        let line = format_redacted_panic(info);
        writer.write_line(&line);
    }));
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use tracing_subscriber::fmt::MakeWriter;
    use tracing_subscriber::layer::SubscriberExt;

    use super::{
        RedactingFields, SENSITIVE_FIELD_NAMES, RotatingLogWriter, build_env_filter,
        install_redacted_panic_hook, is_sensitive_field,
    };

    #[derive(Clone, Default)]
    struct CaptureWriter(Arc<Mutex<Vec<u8>>>);

    impl<'a> MakeWriter<'a> for CaptureWriter {
        type Writer = CaptureGuard;

        fn make_writer(&'a self) -> Self::Writer {
            CaptureGuard(Arc::clone(&self.0))
        }
    }

    struct CaptureGuard(Arc<Mutex<Vec<u8>>>);

    impl Write for CaptureGuard {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().expect("lock").extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn redacting_fields_hides_every_sensitive_value_and_preserves_ids() {
        const SENSITIVE_SENTINELS: [&str; 21] = [
            "SENTINEL_PASSWORD_values",
            "SENTINEL_SECRET_values",
            "SENTINEL_TOKEN_values",
            "SENTINEL_CREDENTIAL_values",
            "SENTINEL_SUBJECT_values",
            "SENTINEL_FROM_values",
            "SENTINEL_TO_values",
            "SENTINEL_CC_values",
            "SENTINEL_BCC_values",
            "SENTINEL_ADDRESS_values",
            "SENTINEL_EMAIL_values",
            "SENTINEL_BODY_values",
            "SENTINEL_TEXT_values",
            "SENTINEL_QUERY_values",
            "SENTINEL_FILENAME_values",
            "SENTINEL_PATH_values",
            "SENTINEL_URL_values",
            "SENTINEL_SMTP_PASSWORD_values",
            "SENTINEL_EMAIL_ADDRESS_values",
            "SENTINEL_FROM_ADDRESS_values",
            "SENTINEL_REMOTE_IMAGE_URL_values",
        ];

        assert!(is_sensitive_field("password"));
        assert!(is_sensitive_field("url"));
        assert!(is_sensitive_field("SMTP_PASSWORD"));
        assert!(is_sensitive_field("email_address"));
        assert!(is_sensitive_field("from_address"));
        assert!(is_sensitive_field("remote_image_url"));
        assert!(is_sensitive_field("remote.image.url"));
        assert!(is_sensitive_field("x-from-y"));
        assert!(is_sensitive_field("r#from"));
        assert!(!is_sensitive_field("account_id"));
        assert!(!is_sensitive_field("message_id"));
        assert!(!is_sensitive_field("fromage"));

        let capture = CaptureWriter::default();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(capture.clone())
            .fmt_fields(RedactingFields);
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(
                target: "mail_core::privacy",
                password = SENSITIVE_SENTINELS[0],
                secret = SENSITIVE_SENTINELS[1],
                token = SENSITIVE_SENTINELS[2],
                credential = SENSITIVE_SENTINELS[3],
                subject = SENSITIVE_SENTINELS[4],
                from = SENSITIVE_SENTINELS[5],
                to = SENSITIVE_SENTINELS[6],
                cc = SENSITIVE_SENTINELS[7],
                bcc = SENSITIVE_SENTINELS[8],
                address = SENSITIVE_SENTINELS[9],
                email = SENSITIVE_SENTINELS[10],
                body = SENSITIVE_SENTINELS[11],
                text = SENSITIVE_SENTINELS[12],
                query = SENSITIVE_SENTINELS[13],
                filename = SENSITIVE_SENTINELS[14],
                path = SENSITIVE_SENTINELS[15],
                url = SENSITIVE_SENTINELS[16],
                smtp_password = SENSITIVE_SENTINELS[17],
                email_address = SENSITIVE_SENTINELS[18],
                from_address = SENSITIVE_SENTINELS[19],
                remote_image_url = SENSITIVE_SENTINELS[20],
                account_id = "01937c00-0000-7000-8000-000000000001",
                message_id = "01937c00-0001-7000-8000-000000000002",
                host = "imap.example.test",
                port = 993,
                "privacy_probe"
            );
        });

        let output = String::from_utf8(capture.0.lock().expect("lock").clone()).expect("utf8");
        for name in SENSITIVE_FIELD_NAMES {
            assert!(
                output.contains(&format!("{name}=[REDACTED]")),
                "missing redaction for {name}: {output}"
            );
        }
        for name in [
            "smtp_password",
            "email_address",
            "from_address",
            "remote_image_url",
        ] {
            assert!(
                output.contains(&format!("{name}=[REDACTED]")),
                "missing compound redaction for {name}: {output}"
            );
        }
        for sentinel in SENSITIVE_SENTINELS {
            assert!(
                !output.contains(sentinel),
                "sensitive value {sentinel} leaked: {output}"
            );
        }
        assert!(
            output.contains("account_id=\"01937c00-0000-7000-8000-000000000001\""),
            "allowed account id was altered: {output}"
        );
        assert!(
            output.contains("message_id=\"01937c00-0001-7000-8000-000000000002\""),
            "allowed message id was altered: {output}"
        );
        assert!(output.contains("host=\"imap.example.test\""), "host missing: {output}");
        assert!(output.contains("port=993"), "port missing: {output}");
    }

    #[test]
    fn redacting_fields_escapes_control_characters_in_messages() {
        let capture = CaptureWriter::default();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(capture.clone())
            .fmt_fields(RedactingFields);
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            tracing::warn!(
                target: "mail_core::privacy",
                "control \u{1b}\u{07}\u{08}\u{0c}\u{7f}\u{9b} end"
            );
        });

        let output = String::from_utf8(capture.0.lock().expect("lock").clone()).expect("utf8");
        for escaped in ["\\x1b", "\\x07", "\\x08", "\\x0c", "\\x7f", "\\u{9b}"] {
            assert!(
                output.contains(escaped),
                "missing escape {escaped}: {output}"
            );
        }
        for raw in ['\u{1b}', '\u{07}', '\u{08}', '\u{0c}', '\u{7f}', '\u{9b}'] {
            assert!(!output.contains(raw), "raw control character leaked: {output}");
        }
    }

    #[test]
    fn redacting_fields_records_error_source_chain() {
        #[derive(Debug)]
        struct ChainError {
            message: &'static str,
            source: Option<Box<ChainError>>,
        }

        impl std::fmt::Display for ChainError {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str(self.message)
            }
        }

        impl std::error::Error for ChainError {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                self.source
                    .as_deref()
                    .map(|error| error as &(dyn std::error::Error + 'static))
            }
        }

        let error = ChainError {
            message: "outer_failure",
            source: Some(Box::new(ChainError {
                message: "root_cause",
                source: None,
            })),
        };

        let capture = CaptureWriter::default();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(capture.clone())
            .fmt_fields(RedactingFields);
        let subscriber = tracing_subscriber::registry().with(layer);

        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(
                target: "mail_core::privacy",
                error = &error as &(dyn std::error::Error + 'static),
                "error_probe"
            );
        });

        let output = String::from_utf8(capture.0.lock().expect("lock").clone()).expect("utf8");
        assert!(output.contains("error_probe"), "message missing: {output}");
        assert!(output.contains("outer_failure"), "outer error missing: {output}");
        assert!(
            output.contains("error.sources=[\"root_cause\"]"),
            "error source chain missing: {output}"
        );
    }

    #[test]
    fn rotating_log_caps_size_and_file_count() {
        let dir = std::env::temp_dir().join(format!("m41l-log-rot-{}", uuid::Uuid::new_v4()));
        let writer = RotatingLogWriter::with_limits(&dir, 256, 3).expect("create writer");

        for i in 0..40 {
            writer.write_line(&format!(
                "event index={i:02} op=sync_check host=imap.example.test port=993"
            ));
        }

        let files: Vec<_> = std::fs::read_dir(&dir)
            .expect("read log dir")
            .map(|e| e.expect("entry").path())
            .collect();
        assert!(files.len() <= 3, "expected <= 3 files, got {}", files.len());
        for path in &files {
            let len = std::fs::metadata(path).expect("meta").len();
            assert!(
                len <= 256,
                "log file {} exceeded cap ({len} > 256)",
                path.display()
            );
        }
        assert!(dir.join("m41-mail.log").exists());
        assert!(dir.join("m41-mail.log.1").exists());
        assert!(dir.join("m41-mail.log.2").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn env_filter_clamps_restricted_crates_to_warn_even_under_trace() {
        let filter = build_env_filter(Some(
            "trace,[secret_span]=trace,mail_core[op]=trace,async_imap=trace,async_imap::client=debug,rustls=error,lettre=info,tokio_rustls=trace,keyring_core=debug",
        ));
        let capture = CaptureWriter::default();
        let layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(capture.clone());
        let subscriber = tracing_subscriber::registry().with(filter).with(layer);

        tracing::subscriber::with_default(subscriber, || {
            let span = tracing::info_span!("secret_span");
            let _entered = span.enter();
            tracing::info!(target: "mail_core::boot", "boot_ok");
            tracing::info!(target: "async_imap", "LEAK_INFO_ASYNC_IMAP");
            tracing::info!(target: "async_imap::client", "LEAK_SUBMODULE");
            tracing::debug!(target: "imap_proto", "LEAK_IMAP_PROTO");
            tracing::info!(target: "lettre", "LEAK_LETTRE");
            tracing::trace!(target: "reqwest", "LEAK_REQWEST");
            tracing::debug!(target: "hyper", "LEAK_HYPER");
            tracing::info!(target: "h2", "LEAK_H2");
            tracing::trace!(target: "rustls", "LEAK_RUSTLS");
            tracing::warn!(target: "rustls", "LEAK_RUSTLS_WARN_UNDER_ERROR");
            tracing::error!(target: "rustls", "RUSTLS_ERROR_ALLOWED");
            tracing::info!(target: "tokio_rustls", "LEAK_TOKIO_RUSTLS");
            tracing::warn!(target: "tokio_rustls", "TOKIO_RUSTLS_WARN_ALLOWED");
            tracing::debug!(target: "rustls_platform_verifier", "LEAK_PLATFORM_VERIFIER");
            tracing::warn!(
                target: "rustls_platform_verifier",
                "PLATFORM_VERIFIER_WARN_ALLOWED"
            );
            tracing::trace!(target: "keyring_core", "LEAK_KEYRING_CORE");
            tracing::info!(target: "keyring_core::entry", "LEAK_KEYRING_CORE_SUB");
            tracing::warn!(target: "keyring_core", "KEYRING_CORE_WARN_ALLOWED");
            tracing::info!(target: "windows_native_keyring_store", "LEAK_WIN_KEYRING");
            tracing::debug!(
                target: "windows_native_keyring_store::store",
                "LEAK_WIN_KEYRING_SUB"
            );
            tracing::warn!(
                target: "windows_native_keyring_store",
                "WIN_KEYRING_WARN_ALLOWED"
            );
        });

        let output = String::from_utf8(capture.0.lock().expect("lock").clone()).expect("utf8");
        assert!(output.contains("boot_ok"));
        assert!(output.contains("RUSTLS_ERROR_ALLOWED"));
        assert!(output.contains("TOKIO_RUSTLS_WARN_ALLOWED"));
        assert!(output.contains("PLATFORM_VERIFIER_WARN_ALLOWED"));
        assert!(output.contains("KEYRING_CORE_WARN_ALLOWED"));
        assert!(output.contains("WIN_KEYRING_WARN_ALLOWED"));
        assert!(!output.contains("LEAK_"));
    }

    #[test]
    fn env_filter_defaults_and_invalid_directives_clamp_safely() {
        for candidate in [None, Some("[only_span]=trace"), Some("not==valid")] {
            let filter = build_env_filter(candidate);
            let capture = CaptureWriter::default();
            let layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .with_writer(capture.clone());
            let subscriber = tracing_subscriber::registry().with(filter).with(layer);

            tracing::subscriber::with_default(subscriber, || {
                tracing::debug!(target: "mail_core::boot", "LEAK_DEBUG_DEFAULT");
                tracing::info!(target: "mail_core::boot", "INFO_ALLOWED");
                tracing::info!(target: "rustls", "LEAK_RUSTLS_INFO");
                tracing::warn!(target: "rustls", "RUSTLS_WARN_ALLOWED");
            });

            let output = String::from_utf8(capture.0.lock().expect("lock").clone()).expect("utf8");
            assert!(output.contains("INFO_ALLOWED"), "missing INFO_ALLOWED for {candidate:?}: {output}");
            assert!(output.contains("RUSTLS_WARN_ALLOWED"), "missing RUSTLS_WARN_ALLOWED for {candidate:?}: {output}");
            assert!(!output.contains("LEAK_"), "unexpected leak for {candidate:?}: {output}");
        }
    }

    #[test]
    fn redacted_panic_hook_writes_redacted_entry_even_when_lock_poisoned() {
        let dir = std::env::temp_dir().join(format!("m41l-panic-{}", uuid::Uuid::new_v4()));
        let writer = RotatingLogWriter::with_limits(&dir, 4096, 3).expect("writer");

        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));

        // Poison RotatingState in another thread so the mutex is released via unwind before testing the panic hook.
        let poison_writer = writer.clone();
        let _ = std::thread::spawn(move || {
            let _held = poison_writer.state.lock().expect("lock");
            panic!("poison mutex");
        })
        .join();
        assert!(writer.state.lock().is_err(), "mutex must now be poisoned");

        install_redacted_panic_hook(writer.clone());

        let secret = "super-secret-app-password-alice@example.com";
        let res = std::panic::catch_unwind(|| {
            panic!("failed auth with {secret}");
        });
        std::panic::set_hook(prev);

        assert!(res.is_err());
        writer.write_line("after_poison=ok");

        let on_disk = std::fs::read_to_string(dir.join("m41-mail.log")).expect("read panic log");
        assert!(on_disk.contains("payload=[REDACTED]"));
        assert!(on_disk.contains("after_poison=ok"));
        assert!(!on_disk.contains(secret));
        assert!(!on_disk.contains("alice@example.com"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotating_log_preserves_utf8_boundaries_and_does_not_truncate_when_backup_locked() {
        let dir = std::env::temp_dir().join(format!("m41l-rot-safe-{}", uuid::Uuid::new_v4()));
        let writer = RotatingLogWriter::with_limits(&dir, 128, 3).expect("writer");

        // Odd-aligned multi-byte payload forces cut offset 128 onto a UTF-8 continuation byte.
        let line = format!("a{}", "é".repeat(80));
        writer.write_line(&line);
        let written = std::fs::read(dir.join("m41-mail.log")).expect("read utf8 log");
        assert_eq!(written.len(), 127);
        let written_str = std::str::from_utf8(&written).expect("valid utf8 after boundary chop");
        assert!(written_str.starts_with("aé"));

        // Verify raw MakeWriter::write_all also chops cleanly on continuation-byte boundary.
        let dir_raw = std::env::temp_dir().join(format!("m41l-rot-raw-{}", uuid::Uuid::new_v4()));
        let raw_writer = RotatingLogWriter::with_limits(&dir_raw, 128, 3).expect("raw writer");
        let mut guard = raw_writer.make_writer();
        guard.write_all(line.as_bytes()).expect("write raw utf8");
        guard.flush().expect("flush");
        let raw_written = std::fs::read(dir_raw.join("m41-mail.log")).expect("read raw utf8 log");
        assert_eq!(raw_written.len(), 127);
        assert!(std::str::from_utf8(&raw_written).is_ok());
        let _ = std::fs::remove_dir_all(&dir_raw);

        // Seed active log with 100 bytes and lock backup .1 so exceeding 128 forces rotate() to fail.
        let dir_lock = std::env::temp_dir().join(format!("m41l-rot-lock-{}", uuid::Uuid::new_v4()));
        let lock_writer = RotatingLogWriter::with_limits(&dir_lock, 128, 3).expect("lock writer");
        let seeded = "s".repeat(99);
        lock_writer.write_line(&seeded);
        let before_bytes = std::fs::read(dir_lock.join("m41-mail.log")).expect("read seeded active");
        assert_eq!(before_bytes.len(), 100);

        let backup1 = dir_lock.join("m41-mail.log.1");
        let locked_backup = std::os::windows::fs::OpenOptionsExt::share_mode(
            std::fs::OpenOptions::new().create(true).write(true).read(true),
            0,
        )
        .open(&backup1)
        .expect("lock backup");

        lock_writer.write_line(&"x".repeat(40));
        let active_after =
            std::fs::read(dir_lock.join("m41-mail.log")).expect("read active after failed rotate");
        assert_eq!(
            active_after, before_bytes,
            "active log must retain seeded contents when backup rename fails"
        );

        drop(locked_backup);
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir_lock);
    }

    #[test]
    fn reopening_writer_preserves_existing_log_size_for_rotation() {
        let dir = std::env::temp_dir().join(format!("m41l-reopen-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create log dir");
        std::fs::write(dir.join("m41-mail.log"), "a".repeat(100)).expect("seed existing log");

        let reopened = RotatingLogWriter::with_limits(&dir, 128, 3).expect("reopen writer");
        reopened.write_line(&"b".repeat(40));

        assert!(
            dir.join("m41-mail.log.1").exists(),
            "reopened writer must account for existing m41-mail.log size before appending"
        );
        assert_eq!(std::fs::metadata(dir.join("m41-mail.log.1")).expect("b1").len(), 100);
        assert_eq!(std::fs::metadata(dir.join("m41-mail.log")).expect("active").len(), 41);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
