//! Structured-field redaction and control-sequence escaping.

use std::error::Error;
use std::fmt;
use std::fmt::Write as _;

use tracing::field::{Field, Visit};
use tracing_subscriber::field::RecordFields;
use tracing_subscriber::fmt::FormatFields;
use tracing_subscriber::fmt::format::Writer;

/// Structured field names whose values are always replaced with `[REDACTED]`.
///
/// Keep this list in sync with the production-source audit in
/// `mail-render/tests/release_audit/source_scanner.rs`.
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
            self.write_field(field, &format_args!("{value} {name}.sources=[{rendered}]"));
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
                        '\n' => self.0.write_str("\\n")?,
                        '\r' => self.0.write_str("\\r")?,
                        '\t' => self.0.write_str("\\t")?,
                        '\x00'..='\x1f' => write!(self.0, "\\x{:02x}", character as u32)?,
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

#[cfg(test)]
mod tests {
    use super::EscapeDebug;

    #[test]
    fn escape_debug_escapes_newlines_tabs_and_control_bytes() {
        let raw = format_args!("line1\nforged=line\r\t\x00\x1b[31m\x7f\u{9b}end");
        let rendered = format!("{:?}", EscapeDebug(&raw));
        for expected in ["\\n", "\\r", "\\t", "\\x00", "\\x1b", "\\x7f", "\\u{9b}"] {
            assert!(
                rendered.contains(expected),
                "missing {expected} in {rendered}"
            );
        }
        for forbidden in ['\n', '\r', '\t', '\x00', '\x1b', '\x7f', '\u{9b}'] {
            assert!(
                !rendered.contains(forbidden),
                "raw control char leaked in {rendered}"
            );
        }
    }
}
