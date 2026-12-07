//! Pure fixed-point attachment filename sanitization, safe-open classification,
//! and human-readable byte size formatting.

/// Maximum sanitized attachment filename length in UTF-8 bytes.
pub const MAX_ATTACHMENT_FILENAME_BYTES: usize = 120;

/// Fallback filename used when sanitization leaves an empty or invalid name.
pub const FALLBACK_ATTACHMENT_FILENAME: &str = "attachment.bin";

/// Strictly allowlisted safe-open file extensions (lowercase, without leading dot).
///
/// Every extension outside this list — including Windows executables, scripts,
/// launchers, archives/containers, macro-enabled Office files, unsanitized HTML/SVG/XML,
/// and extensionless files — is strictly `AttachmentSafety::SaveOnly`.
pub const SAFE_OPEN_EXTENSIONS: &[&str] = &[
    "pdf", "txt", "csv", "png", "jpg", "jpeg", "gif", "webp", "bmp", "mp3", "wav", "mp4", "docx",
    "xlsx", "pptx", "odt", "ods", "odp", "rtf",
];

/// Security classification governing whether an attachment may be opened directly
/// via the OS default handler or restricted to `Save` only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttachmentSafety {
    SafeOpen,
    SaveOnly,
}

/// Sanitizes an untrusted attachment filename to a fixed-point Windows-safe name.
///
/// Strips path separators (`/`, `\`), Windows-illegal characters (`:`, `<`, `>`, `"`, `|`,
/// `?`, `*`), C0/C1 control characters, Unicode BiDi override/isolate/mark characters
/// (`U+202A`–`U+202E`, `U+2066`–`U+2069`, `U+200E`, `U+200F`, `U+061C`), `..` sequences,
/// and trailing dots/whitespace; rewrites Win32 reserved device stems (`CON`, `PRN`, `AUX`,
/// `NUL`, `COM0`–`COM9`, `LPT0`–`LPT9`, `CONIN$`, `CONOUT$`); caps UTF-8 byte length at
/// `<= 120` bytes while preserving extensions and UTF-8 char boundaries; and falls back to
/// `"attachment.bin"`.
pub fn sanitize_attachment_filename(raw: &str) -> String {
    let mut current = raw.to_owned();
    // Bounded fixed-point loop guarantees idempotence (`sanitize(sanitize(x)) == sanitize(x)`).
    for _ in 0..8 {
        let next = sanitize_once(&current);
        if next == current {
            return next;
        }
        current = next;
    }
    current
}

/// Classifies an attachment filename against the strict 19-extension safe-open allowlist.
pub fn classify_attachment(filename: &str) -> AttachmentSafety {
    let sanitized = sanitize_attachment_filename(filename);
    match extract_extension_lower(&sanitized) {
        Some(ext) if SAFE_OPEN_EXTENSIONS.contains(&ext.as_str()) => AttachmentSafety::SafeOpen,
        _ => AttachmentSafety::SaveOnly,
    }
}

/// Formats the explicit save-only warning label (e.g. `Save only (.exe)` or `Save only`).
pub fn save_only_label(filename: &str) -> String {
    let sanitized = sanitize_attachment_filename(filename);
    match extract_extension_lower(&sanitized) {
        Some(ext) => format!("Save only (.{ext})"),
        None => String::from("Save only"),
    }
}

/// Extracts the lowercased final extension (without dot) from a sanitized filename,
/// returning `None` for extensionless names or dotfiles with an empty stem.
pub fn extract_extension_lower(sanitized_filename: &str) -> Option<String> {
    let (stem, ext) = sanitized_filename.rsplit_once('.')?;
    if stem.is_empty() || ext.is_empty() {
        return None;
    }
    Some(ext.to_ascii_lowercase())
}

/// Formats an attachment byte size into a compact human-readable string.
pub fn format_attachment_size(size_bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let bytes_f = size_bytes as f64;
    if size_bytes < 1024 {
        format!("{size_bytes} B")
    } else if bytes_f < MB {
        format_unit(bytes_f / KB, "KB")
    } else if bytes_f < GB {
        format_unit(bytes_f / MB, "MB")
    } else {
        format_unit(bytes_f / GB, "GB")
    }
}

fn format_unit(value: f64, unit: &str) -> String {
    if value >= 100.0 {
        format!("{value:.0} {unit}")
    } else {
        let formatted = format!("{value:.1}");
        let trimmed = formatted.strip_suffix(".0").unwrap_or(&formatted);
        format!("{trimmed} {unit}")
    }
}

fn sanitize_once(input: &str) -> String {
    let mut cleaned = String::with_capacity(input.len());
    for ch in input.chars() {
        if is_forbidden_char(ch) {
            continue;
        }
        cleaned.push(ch);
    }

    while cleaned.contains("..") {
        cleaned = cleaned.replace("..", "");
    }

    let trimmed = cleaned
        .trim_start_matches(char::is_whitespace)
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());

    if trimmed.is_empty() || trimmed == "." {
        return String::from(FALLBACK_ATTACHMENT_FILENAME);
    }

    let mut result = trimmed.to_owned();

    if has_win32_reserved_stem(&result) {
        result.insert(0, '_');
    }

    if result.len() > MAX_ATTACHMENT_FILENAME_BYTES {
        result = truncate_utf8_preserving_extension(&result, MAX_ATTACHMENT_FILENAME_BYTES);
    }

    let final_trimmed = result
        .trim_start_matches(char::is_whitespace)
        .trim_end_matches(|c: char| c == '.' || c.is_whitespace());

    if final_trimmed.is_empty() || final_trimmed == "." {
        String::from(FALLBACK_ATTACHMENT_FILENAME)
    } else {
        final_trimmed.to_owned()
    }
}

fn is_forbidden_char(ch: char) -> bool {
    if ch.is_control() {
        return true;
    }
    if matches!(ch, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
        return true;
    }
    matches!(
        ch,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
    )
}

fn has_win32_reserved_stem(name: &str) -> bool {
    let stem = match name.find('.') {
        Some(idx) => &name[..idx],
        None => name,
    };
    let stem = stem.trim_end_matches(char::is_whitespace);
    if stem.is_empty() {
        return false;
    }
    let upper = stem.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "CONIN$"
            | "CONOUT$"
            | "COM0"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT0"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn truncate_utf8_preserving_extension(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_owned();
    }

    if let Some(dot_idx) = name.rfind('.')
        && dot_idx > 0
    {
        let ext = &name[dot_idx..];
        // Preserve reasonable extensions (<= 32 bytes) when at least 1 byte remains for the stem.
        if ext.len() <= 32 && ext.len() < max_bytes {
            let max_stem = max_bytes - ext.len();
            let stem_cut = floor_char_boundary(&name[..dot_idx], max_stem);
            let stem = name[..stem_cut].trim_end_matches(|c: char| c == '.' || c.is_whitespace());
            if !stem.is_empty() {
                return format!("{stem}{ext}");
            }
        }
        // Unpreservable or oversized extension: append `.bin` so raw byte truncation can never
        // land on an earlier embedded extension (e.g. `payload.pdf.<40-char-ext>` -> `...pdf`).
        let prefix_budget = max_bytes.saturating_sub(4);
        let cut = floor_char_boundary(name, prefix_budget);
        let prefix = name[..cut].trim_end_matches(|c: char| c == '.' || c.is_whitespace());
        return if prefix.is_empty() {
            String::from(FALLBACK_ATTACHMENT_FILENAME)
        } else {
            format!("{prefix}.bin")
        };
    }

    let cut = floor_char_boundary(name, max_bytes);
    name[..cut].to_owned()
}

fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    if max_bytes >= s.len() {
        return s.len();
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

#[cfg(test)]
mod tests {
    use super::{
        AttachmentSafety, FALLBACK_ATTACHMENT_FILENAME, MAX_ATTACHMENT_FILENAME_BYTES,
        SAFE_OPEN_EXTENSIONS, classify_attachment, format_attachment_size,
        sanitize_attachment_filename, save_only_label,
    };

    #[test]
    fn sanitizes_traversal_bidi_controls_illegal_chars_and_trailing_dots() {
        let evil = "../../evil\u{202E}fdp.exe";
        let sanitized = sanitize_attachment_filename(evil);
        assert_eq!(sanitized, "evilfdp.exe");
        assert_eq!(sanitize_attachment_filename(&sanitized), sanitized);

        assert_eq!(sanitize_attachment_filename("  foo..  "), "foo");
        assert_eq!(
            sanitize_attachment_filename("a:b*c?d<e>f|g\"h/i\\j.txt"),
            "abcdefghij.txt"
        );
        assert_eq!(
            sanitize_attachment_filename("ab\x00\x07\x1F\x7F\u{0085}\u{009F}cd.pdf"),
            "abcd.pdf"
        );
        assert_eq!(
            sanitize_attachment_filename(
                "x\u{202A}\u{202B}\u{202C}\u{202D}\u{202E}\u{2066}\u{2067}\u{2068}\u{2069}\u{200E}\u{200F}\u{061C}y.png"
            ),
            "xy.png"
        );
        assert_eq!(
            sanitize_attachment_filename(""),
            FALLBACK_ATTACHMENT_FILENAME
        );
        assert_eq!(
            sanitize_attachment_filename("   ...///\\\\\\   "),
            FALLBACK_ATTACHMENT_FILENAME
        );
    }

    #[test]
    fn rewrites_all_win32_reserved_device_stems_idempotently() {
        let reserved = [
            "CON",
            "con.txt",
            "PRN.pdf",
            "AUX",
            "NUL.exe",
            "CONIN$",
            "CONOUT$.txt",
            "COM0",
            "COM1.csv",
            "COM9",
            "LPT0",
            "LPT1.docx",
            "LPT9",
        ];
        for raw in reserved {
            let sanitized = sanitize_attachment_filename(raw);
            assert!(
                sanitized.starts_with('_'),
                "expected reserved stem rewrite for {raw}, got {sanitized}"
            );
            assert_eq!(
                sanitize_attachment_filename(&sanitized),
                sanitized,
                "not idempotent for {raw}"
            );
        }
        assert_eq!(sanitize_attachment_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_attachment_filename("NUL"), "_NUL");
    }

    #[test]
    fn caps_utf8_byte_length_preserving_extension_and_char_boundaries() {
        // Multi-byte UTF-8 characters (3-byte CJK + 4-byte emoji) exceeding 120 bytes.
        let long_cjk = format!("{}.pdf", "文".repeat(60));
        let sanitized = sanitize_attachment_filename(&long_cjk);
        assert!(sanitized.len() <= MAX_ATTACHMENT_FILENAME_BYTES);
        assert!(sanitized.ends_with(".pdf"));
        assert_eq!(sanitize_attachment_filename(&sanitized), sanitized);

        let long_emoji = "🔥".repeat(50);
        let sanitized_emoji = sanitize_attachment_filename(&long_emoji);
        assert!(sanitized_emoji.len() <= MAX_ATTACHMENT_FILENAME_BYTES);
        assert_eq!(
            sanitize_attachment_filename(&sanitized_emoji),
            sanitized_emoji
        );

        // Truncating a reserved stem at the 120-byte boundary stays valid and idempotent.
        let tricky = format!("CON{}.txt", "a".repeat(200));
        let sanitized_tricky = sanitize_attachment_filename(&tricky);
        assert!(sanitized_tricky.len() <= MAX_ATTACHMENT_FILENAME_BYTES);
        assert!(sanitized_tricky.ends_with(".txt"));
        assert_eq!(
            sanitize_attachment_filename(&sanitized_tricky),
            sanitized_tricky
        );

        // Oversized (> 32-byte) extension cannot truncate onto an embedded `.pdf` suffix.
        let spoof = format!("{}.pdf.{}", "a".repeat(116), "x".repeat(40));
        let sanitized_spoof = sanitize_attachment_filename(&spoof);
        assert!(sanitized_spoof.len() <= MAX_ATTACHMENT_FILENAME_BYTES);
        assert!(
            sanitized_spoof.ends_with(".bin"),
            "expected .bin suffix, got {sanitized_spoof}"
        );
        assert_eq!(classify_attachment(&spoof), AttachmentSafety::SaveOnly);
        assert_eq!(
            sanitize_attachment_filename(&sanitized_spoof),
            sanitized_spoof
        );
    }

    #[test]
    fn safe_open_allowlist_has_exact_19_extensions_and_blocks_all_dangerous_types() {
        assert_eq!(SAFE_OPEN_EXTENSIONS.len(), 19);

        for ext in SAFE_OPEN_EXTENSIONS {
            let lower = format!("report.{ext}");
            let upper = format!("REPORT.{}", ext.to_ascii_uppercase());
            assert_eq!(
                classify_attachment(&lower),
                AttachmentSafety::SafeOpen,
                "expected SafeOpen for {lower}"
            );
            assert_eq!(
                classify_attachment(&upper),
                AttachmentSafety::SafeOpen,
                "expected SafeOpen for {upper}"
            );
        }

        let blocked = [
            "setup.exe",
            "run.bat",
            "script.ps1",
            "launch.cmd",
            "shortcut.lnk",
            "screen.scr",
            "installer.msi",
            "macro.vbs",
            "app.js",
            "page.html",
            "page.htm",
            "vector.svg",
            "data.xml",
            "archive.zip",
            "archive.7z",
            "disk.iso",
            "macro.docm",
            "macro.xlsm",
            "macro.pptm",
            "README",
            ".pdf",
            "invoice.pdf.exe",
            "../../evil\u{202E}fdp.exe",
        ];
        for name in blocked {
            assert_eq!(
                classify_attachment(name),
                AttachmentSafety::SaveOnly,
                "expected SaveOnly for {name}"
            );
        }

        assert_eq!(save_only_label("setup.EXE"), "Save only (.exe)");
        assert_eq!(save_only_label("macro.docm"), "Save only (.docm)");
        assert_eq!(save_only_label("README"), "Save only");
    }

    #[test]
    fn formats_attachment_sizes_cleanly() {
        assert_eq!(format_attachment_size(0), "0 B");
        assert_eq!(format_attachment_size(512), "512 B");
        assert_eq!(format_attachment_size(1024), "1 KB");
        assert_eq!(format_attachment_size(1536), "1.5 KB");
        assert_eq!(format_attachment_size(250 * 1024), "250 KB");
        assert_eq!(format_attachment_size(2 * 1024 * 1024), "2 MB");
        assert_eq!(format_attachment_size(3_670_016), "3.5 MB");
    }
}
