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

/// Strips `<style>`/`<script>` blocks and HTML tags (decoding basic entities) to plain text
/// for preview snippets and local FTS5 indexing.
pub fn strip_html_to_plain(html: &str) -> String {
    let mut out = String::with_capacity(html.len().min(1024));
    let bytes = html.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'<' {
            let rest = &html[i..];
            if let Some(skip_len) = skip_ignored_html_block(rest, "style")
                .or_else(|| skip_ignored_html_block(rest, "script"))
            {
                i += skip_len;
                out.push(' ');
                continue;
            }
            if let Some(close) = rest.find('>') {
                i += close + 1;
                out.push(' ');
                continue;
            }
            out.push('<');
            i += 1;
            continue;
        }
        let Some(ch) = html[i..].chars().next() else {
            break;
        };
        if ch == '&'
            && let Some((decoded, consumed)) = decode_basic_html_entity(&html[i..])
        {
            out.push_str(decoded);
            i += consumed;
            continue;
        }
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn skip_ignored_html_block(rest: &str, tag: &str) -> Option<usize> {
    let after_lt = rest.strip_prefix('<')?;
    if after_lt
        .as_bytes()
        .get(..tag.len())
        .is_none_or(|b| !b.eq_ignore_ascii_case(tag.as_bytes()))
    {
        return None;
    }
    let next_byte = after_lt.as_bytes().get(tag.len()).copied();
    if !matches!(next_byte, Some(b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/')) {
        return None;
    }
    if let Some(gt) = rest.find('>')
        && rest[..gt].trim_end().ends_with('/')
    {
        return Some(gt + 1);
    }
    let bytes = rest.as_bytes();
    let tag_bytes = tag.as_bytes();
    let needle_len = 2 + tag_bytes.len();
    let mut pos = 1 + tag_bytes.len();
    while pos + needle_len <= bytes.len() {
        if bytes[pos] == b'<'
            && bytes[pos + 1] == b'/'
            && bytes[pos + 2..pos + needle_len].eq_ignore_ascii_case(tag_bytes)
            && matches!(
                bytes.get(pos + needle_len).copied(),
                Some(b'>' | b' ' | b'\t' | b'\r' | b'\n')
            )
            && let Some(gt) = rest[pos + needle_len..].find('>')
        {
            return Some(pos + needle_len + gt + 1);
        }
        pos += 1;
    }
    Some(rest.len())
}

fn decode_basic_html_entity(s: &str) -> Option<(&'static str, usize)> {
    const ENTITIES: [(&str, &str); 6] = [
        ("&nbsp;", " "),
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&#39;", "'"),
    ];
    for (pat, repl) in ENTITIES {
        if s.as_bytes()
            .get(..pat.len())
            .is_some_and(|b| b.eq_ignore_ascii_case(pat.as_bytes()))
        {
            return Some((repl, pat.len()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{normalize_preview_snippet, strip_html_to_plain};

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
        assert_eq!(
            normalize_preview_snippet("foo\u{0007}bar\u{009F}baz", 120),
            "foobarbaz"
        );
    }

    #[test]
    fn truncates_safely_on_multibyte_boundaries() {
        let raw = "Café ☕ morning";
        assert_eq!(normalize_preview_snippet(raw, 6), "Café ☕");
        assert_eq!(normalize_preview_snippet(raw, 0), "");
        assert_eq!(normalize_preview_snippet("   \n\t ", 10), "");
    }

    #[test]
    fn strips_html_tags_styles_scripts_and_basic_entities() {
        let html = "<html><head><style>body{color:red}</style><script>alert(1)</script></head>\
                    <body><p>Hello&nbsp;<b>Alice &amp; Bob</b></p></body></html>";
        let plain = strip_html_to_plain(html);
        assert_eq!(normalize_preview_snippet(&plain, 120), "Hello Alice & Bob");

        let self_closing = "<div><script src=\"app.js\"/><style/>Visible body</div>";
        assert_eq!(
            normalize_preview_snippet(&strip_html_to_plain(self_closing), 120),
            "Visible body"
        );

        let false_close = "<style>/* </stylesheet> */ .a{color:blue}</style><script>const s = \"</scripture>\";</script>Real text";
        assert_eq!(
            normalize_preview_snippet(&strip_html_to_plain(false_close), 120),
            "Real text"
        );

        let unclosed_lt = "<p>Price < $50 today";
        assert_eq!(
            normalize_preview_snippet(&strip_html_to_plain(unclosed_lt), 120),
            "Price < $50 today"
        );
    }
}
