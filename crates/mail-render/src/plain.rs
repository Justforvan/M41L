//! Zero-network plain-text normalization and preview snippet helpers.

/// Normalizes raw message preview text into a single-line bounded snippet.
///
/// Strips C0/C1 control characters and Unicode bidirectional override markers,
/// collapses runs of whitespace to a single ASCII space, and truncates safely
/// at a UTF-8 character boundary to at most `max_chars` Unicode scalar values.
pub fn normalize_preview_snippet(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let mut out = String::with_capacity(input.len().min(max_chars.saturating_mul(4)));
    let mut prev_space = true;
    let mut count = 0usize;

    for ch in input.chars() {
        if is_bidi_or_zero_width(ch) || (ch.is_control() && !ch.is_whitespace()) {
            continue;
        }
        if ch.is_whitespace() {
            if !prev_space && count < max_chars {
                out.push(' ');
                count += 1;
                prev_space = true;
            }
            continue;
        }
        if count >= max_chars {
            break;
        }
        out.push(ch);
        count += 1;
        prev_space = false;
    }

    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn is_bidi_or_zero_width(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::normalize_preview_snippet;

    #[test]
    fn collapses_multiline_whitespace_and_trims() {
        let raw = "  Hello,\r\n\tworld!   This   is   calm.\n\n";
        assert_eq!(
            normalize_preview_snippet(raw, 120),
            "Hello, world! This is calm."
        );
    }

    #[test]
    fn strips_controls_and_bidi_overrides() {
        let raw = "Order\u{202E}123\u{0007}\nConfirmed\u{200B}!";
        assert_eq!(normalize_preview_snippet(raw, 120), "Order123 Confirmed!");
        assert_eq!(normalize_preview_snippet("foo\u{0007}bar\u{009F}baz", 120), "foobarbaz");
    }

    #[test]
    fn truncates_safely_on_multibyte_boundaries() {
        let raw = "Café ☕ morning";
        assert_eq!(normalize_preview_snippet(raw, 6), "Café ☕");
        assert_eq!(normalize_preview_snippet(raw, 0), "");
        assert_eq!(normalize_preview_snippet("   \n\t ", 10), "");
    }
}
