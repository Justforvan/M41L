//! Zero-JS Native HTML sanitization profile (`ammonia 4.2.5` + `cssparser 0.38.0`).
//!
//! Enforces the 5 MB raw HTML cap, `UrlRelative::Deny`, `http`/`https`/`mailto` URL schemes,
//! `cid:` strictly on `<img src>` via `attribute_filter`, dangerous tag/attribute/CSS stripping,
//! and remote `http`/`https` image URL extraction & blocking with zero outbound network calls.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use ammonia::{Builder, UrlRelative};
use cssparser::{Parser, Token};
use url::Url;

use crate::RenderError;

/// Maximum raw HTML payload accepted by the sanitizer (5 MB).
pub const MAX_RAW_HTML_BYTES: usize = 5 * 1024 * 1024;

/// Output of the Native zero-JS HTML sanitization pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizeNativeResult {
    pub sanitized_html: String,
    pub remote_image_urls: Vec<String>,
    pub cid_ids: Vec<String>,
}

fn has_cid_prefix(s: &str) -> bool {
    s.as_bytes()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case(b"cid:"))
}

/// Normalizes a MIME `Content-ID` or `cid:` URI into a canonical lowercased lookup key.
///
/// Strips surrounding whitespace, optional case-insensitive `cid:` prefix, and optional `<...>`,
/// percent-decodes valid RFC 2392 `%XX` UTF-8 sequences, rejects control characters, and
/// lowercases ASCII. Returns `None` if empty or invalid.
pub fn normalize_cid(raw: &str) -> Option<String> {
    let mut s = raw.trim();
    if has_cid_prefix(s) {
        s = s[4..].trim();
    }
    let decoded = percent_decode_cid_utf8(s);
    let mut trimmed = decoded.trim();
    if let Some(inner) = trimmed.strip_prefix('<').and_then(|v| v.strip_suffix('>')) {
        trimmed = inner.trim();
    }
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    Some(trimmed.to_ascii_lowercase())
}

fn percent_decode_cid_utf8(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().contains(&b'%') {
        return Cow::Borrowed(input);
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    match String::from_utf8(out) {
        Ok(s) => Cow::Owned(s),
        Err(_) => Cow::Borrowed(input),
    }
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitizes untrusted HTML using the Native zero-JS profile.
///
/// - Rejects payloads exceeding [`MAX_RAW_HTML_BYTES`] (`5 MB`).
/// - Strips `<script>`, `<style>`, `<iframe>`, `<object>`, `<embed>`, `<form>`, `<input>`,
///   `<button>`, `<meta>`, `<base>`, `<link>`, `<svg>`, `<math>`, `srcset`, `ping`, and raw
///   `background` attributes.
/// - Allows `cid:` strictly on `<img src>` via `attribute_filter` and collects normalized CIDs.
/// - Blocks and extracts remote `http`/`https` image URLs (both `<img src>` and inline CSS
///   `url(...)`) with zero outbound network requests.
/// - Sanitizes inline `style` attributes with `cssparser` (stripping `@import`, `position: fixed`,
///   `behavior`, `-moz-binding`, `expression`, and `url(...)`) plus `ammonia::filter_style_properties`.
pub fn sanitize_native_html(raw_html: &str) -> Result<SanitizeNativeResult, RenderError> {
    if raw_html.len() > MAX_RAW_HTML_BYTES {
        return Err(RenderError::BodyTooLarge {
            limit_bytes: MAX_RAW_HTML_BYTES,
        });
    }

    let remote_urls = Arc::new(Mutex::new(Vec::<String>::new()));
    let cid_ids = Arc::new(Mutex::new(Vec::<String>::new()));

    let remote_urls_cb = Arc::clone(&remote_urls);
    let cid_ids_cb = Arc::clone(&cid_ids);

    let mut builder = Builder::default();

    // Remove dangerous tags and strip their content cleanly.
    builder.rm_tags([
        "script", "style", "iframe", "object", "embed", "form", "input", "button", "meta", "base",
        "link", "svg", "math", "textarea", "select", "option", "audio", "video", "source",
        "picture", "canvas", "noscript", "template",
    ]);
    builder.add_clean_content_tags([
        "script", "style", "iframe", "object", "embed", "svg", "math", "noscript", "template",
    ]);

    // Explicitly remove dangerous attributes across tags.
    builder.rm_generic_attributes(["ping", "background", "srcset"]);
    builder.rm_tag_attributes("a", ["ping"]);
    builder.rm_tag_attributes("img", ["srcset", "sizes", "loading", "usemap", "ismap"]);
    builder.rm_tag_attributes("table", ["background"]);
    builder.rm_tag_attributes("td", ["background"]);
    builder.rm_tag_attributes("th", ["background"]);
    builder.rm_tag_attributes("tr", ["background"]);
    builder.rm_tag_attributes("body", ["background"]);

    // Allow inline `style` attribute, filtered by both our cssparser pass and ammonia's allowlist.
    builder.add_generic_attributes(["style"]);
    builder.filter_style_properties(HashSet::from([
        "color",
        "background-color",
        "font-family",
        "font-size",
        "font-style",
        "font-weight",
        "line-height",
        "text-align",
        "text-decoration",
        "margin",
        "margin-top",
        "margin-bottom",
        "margin-left",
        "margin-right",
        "padding",
        "padding-top",
        "padding-bottom",
        "padding-left",
        "padding-right",
        "border",
        "border-top",
        "border-bottom",
        "border-left",
        "border-right",
        "border-collapse",
        "border-radius",
        "width",
        "max-width",
        "height",
        "vertical-align",
        "white-space",
        "list-style-type",
    ]));

    // Deny relative URLs; allow http/https/mailto plus `cid` (restricted strictly to `<img src>`
    // inside `attribute_filter` below).
    builder.url_relative(UrlRelative::Deny);
    builder.url_schemes(HashSet::from(["http", "https", "mailto", "cid"]));

    builder.attribute_filter(move |element, attribute, value| {
        if attribute.eq_ignore_ascii_case("style") {
            let mut extracted = Vec::new();
            let cleaned = sanitize_inline_style(value, &mut extracted);
            if !extracted.is_empty()
                && let Ok(mut guard) = remote_urls_cb.lock()
            {
                for url in extracted {
                    push_unique(&mut guard, url);
                }
            }
            return if cleaned.is_empty() {
                None
            } else {
                Some(Cow::Owned(cleaned))
            };
        }

        if element.eq_ignore_ascii_case("img") && attribute.eq_ignore_ascii_case("src") {
            let trimmed = value.trim();
            if has_cid_prefix(trimmed) {
                let norm = normalize_cid(trimmed)?;
                if let Ok(mut guard) = cid_ids_cb.lock() {
                    push_unique(&mut guard, norm.clone());
                }
                return Some(Cow::Owned(format!("cid:{norm}")));
            }
            if let Some(remote) = extract_remote_http_url(trimmed)
                && let Ok(mut guard) = remote_urls_cb.lock()
            {
                push_unique(&mut guard, remote);
            }
            // Block all remote / non-cid `<img src>` in the DOM.
            return None;
        }

        // Reject `cid:` on every URL-bearing attribute other than `<img src>`.
        if matches!(
            attribute.to_ascii_lowercase().as_str(),
            "href" | "src" | "action" | "formaction" | "poster" | "cite" | "longdesc" | "usemap"
        ) {
            let trimmed = value.trim();
            if has_cid_prefix(trimmed) {
                return None;
            }
        }

        Some(Cow::Borrowed(value))
    });

    let sanitized_html = builder.clean(raw_html).to_string();

    let remote_image_urls = remote_urls
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let cid_ids = cid_ids.lock().map(|g| g.clone()).unwrap_or_default();

    Ok(SanitizeNativeResult {
        sanitized_html,
        remote_image_urls,
        cid_ids,
    })
}

/// Sanitizes an inline CSS `style="..."` value using `cssparser 0.38.0`.
///
/// Extracts any `http`/`https` `url(...)` values into `extracted_remote_urls` and strips
/// `@import`, `position: fixed`/`sticky`, `behavior`, `-moz-binding`, `expression(...)`,
/// and any declaration referencing `url(...)`.
pub(crate) fn sanitize_inline_style(
    raw_style: &str,
    extracted_remote_urls: &mut Vec<String>,
) -> String {
    let mut safe_decls = Vec::new();

    // Use cssparser to tokenize each `;`-delimited declaration accurately.
    for decl_slice in split_css_declarations(raw_style) {
        let decl_trimmed = strip_leading_css_comments(decl_slice);
        if decl_trimmed.is_empty() {
            continue;
        }
        // Strip `@import` or any at-rule embedded in inline style.
        if decl_trimmed.starts_with('@') {
            extract_urls_from_css_fragment(decl_trimmed, extracted_remote_urls);
            continue;
        }

        let Some((prop_raw, val_raw)) = decl_trimmed.split_once(':') else {
            continue;
        };
        let prop = prop_raw.trim().to_ascii_lowercase();
        let val = val_raw.trim();
        if prop.is_empty() || val.is_empty() {
            continue;
        }

        // Always inspect value tokens for `url(...)` so tracking pixels in CSS are extracted.
        let has_url_or_dangerous_fn =
            extract_urls_from_css_fragment(val, extracted_remote_urls);

        // Explicitly block dangerous properties and values.
        if matches!(prop.as_str(), "behavior" | "-moz-binding" | "position") {
            continue;
        }
        if has_url_or_dangerous_fn {
            continue;
        }

        safe_decls.push(format!("{prop}: {val}"));
    }

    safe_decls.join("; ")
}

/// Scans a CSS fragment with `cssparser 0.38.0`, extracting any `http`/`https` URLs from
/// `url(...)` tokens/functions and returning `true` if any `url(...)`, `expression(...)`,
/// `@import`, or bad URL token was encountered.
fn extract_urls_from_css_fragment(fragment: &str, out_urls: &mut Vec<String>) -> bool {
    let mut parser = Parser::new(fragment);
    scan_css_tokens(&mut parser, out_urls)
}

fn scan_css_tokens(parser: &mut Parser<'_>, out_urls: &mut Vec<String>) -> bool {
    let mut found_unsafe = false;
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::UnquotedUrl(u) => {
                found_unsafe = true;
                if let Some(remote) = extract_remote_http_url(u.as_ref()) {
                    push_unique(out_urls, remote);
                }
            }
            Token::BadUrl(_) => {
                found_unsafe = true;
            }
            Token::AtKeyword(kw) if kw.eq_ignore_ascii_case("import") => {
                found_unsafe = true;
            }
            Token::Function(name) => {
                let is_url = name.eq_ignore_ascii_case("url")
                    || name.eq_ignore_ascii_case("image-set")
                    || name.eq_ignore_ascii_case("-webkit-image-set");
                let is_expr = name.eq_ignore_ascii_case("expression");
                if is_url || is_expr {
                    found_unsafe = true;
                }
                let _ = parser.parse_nested_block(|nested| {
                    if is_url {
                        while let Ok(inner) = nested.next() {
                            match inner {
                                Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                                    if let Some(remote) = extract_remote_http_url(s.as_ref()) {
                                        push_unique(out_urls, remote);
                                    }
                                }
                                Token::Function(inner_name)
                                    if inner_name.eq_ignore_ascii_case("url") =>
                                {
                                    let _ = nested.parse_nested_block(|url_nested| {
                                        while let Ok(url_tok) = url_nested.next() {
                                            if let Token::QuotedString(s) | Token::UnquotedUrl(s) =
                                                url_tok
                                                && let Some(remote) =
                                                    extract_remote_http_url(s.as_ref())
                                            {
                                                push_unique(out_urls, remote);
                                            }
                                        }
                                        Ok::<_, cssparser::ParseError<()>>(())
                                    });
                                }
                                _ => {}
                            }
                        }
                    } else if scan_css_tokens(nested, out_urls) {
                        found_unsafe = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let _ = parser.parse_nested_block(|nested| {
                    if scan_css_tokens(nested, out_urls) {
                        found_unsafe = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
            }
            _ => {}
        }
    }
    found_unsafe
}

fn strip_leading_css_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        let Some(rest) = s.strip_prefix("/*") else {
            return s.trim_end();
        };
        match rest.find("*/") {
            Some(end) => s = &rest[end + 2..],
            None => return "",
        }
    }
}

/// Splits an inline CSS declaration list on top-level `;` while respecting comments, quotes, and parentheses.
fn split_css_declarations(raw: &str) -> Vec<&str> {
    let bytes = raw.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0;
    let mut paren_depth: usize = 0;
    let mut quote: Option<u8> = None;
    let mut escaped = false;
    let mut i = 0;

    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        match b {
            b'\'' | b'"' => quote = Some(b),
            b'(' => paren_depth = paren_depth.saturating_add(1),
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b';' if paren_depth == 0 => {
                parts.push(&raw[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if start < raw.len() {
        parts.push(&raw[start..]);
    }
    parts
}

fn extract_remote_http_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(|h| !h.is_empty())
    {
        Some(parsed.into())
    } else {
        None
    }
}

fn push_unique(vec: &mut Vec<String>, item: String) {
    if !vec.iter().any(|existing| existing == &item) {
        vec.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_html_over_5mb() {
        let huge = "a".repeat(MAX_RAW_HTML_BYTES + 1);
        let err = sanitize_native_html(&huge).expect_err("must reject > 5 MB");
        assert_eq!(
            err,
            RenderError::BodyTooLarge {
                limit_bytes: MAX_RAW_HTML_BYTES
            }
        );
    }

    #[test]
    fn strips_dangerous_tags_attributes_and_css_and_extracts_remote_urls() {
        let html = r#"
            <html>
              <head>
                <base href="https://evil.test/">
                <meta http-equiv="refresh" content="0;url=https://evil.test">
                <link rel="stylesheet" href="https://evil.test/x.css">
                <style>body { background: url(https://evil.test/s.png); }</style>
                <script>alert('xss')</script>
              </head>
              <body background="https://evil.test/bg.png">
                <p onclick="alert(1)" style="color: #111; position: fixed; background-image: url(https://tracker.example/p.gif); behavior: url(x.htc); -moz-binding: url(y.xml)">Hello</p>
                <iframe src="https://evil.test"></iframe>
                <object data="https://evil.test/a.swf"></object>
                <embed src="https://evil.test/b.swf">
                <form action="https://evil.test"><input type="text"><button>Go</button></form>
                <svg><script>alert(2)</script></svg>
                <math><mi>x</mi></math>
                <img src="https://cdn.example/hero.png" srcset="https://cdn.example/hero2x.png 2x" alt="Hero">
                <img src="cid:<Logo@Example.COM>" alt="Logo">
                <a href="https://example.com" ping="https://tracker.example/ping">Visit</a>
                <a href="cid:should-be-blocked">Bad cid link</a>
                <a href="/relative/path">Relative</a>
              </body>
            </html>
        "#;

        let res = sanitize_native_html(html).expect("sanitize succeeds");
        let lower = res.sanitized_html.to_ascii_lowercase();

        for forbidden in [
            "<script",
            "<style",
            "<iframe",
            "<object",
            "<embed",
            "<form",
            "<input",
            "<button",
            "<meta",
            "<base",
            "<link",
            "<svg",
            "<math",
            "onclick",
            "srcset",
            "ping=",
            "background=",
            "position:",
            "behavior:",
            "-moz-binding",
            "tracker.example",
            "cdn.example",
            "evil.test",
            "href=\"/relative",
            "href=\"cid:",
        ] {
            assert!(
                !lower.contains(forbidden),
                "sanitized HTML must not contain {forbidden:?}; got: {}",
                res.sanitized_html
            );
        }

        assert!(res.sanitized_html.contains("Hello"));
        assert!(res.sanitized_html.contains("src=\"cid:logo@example.com\""));
        assert!(res.sanitized_html.contains("href=\"https://example.com\""));
        assert_eq!(res.cid_ids, vec!["logo@example.com".to_owned()]);
        assert_eq!(
            res.remote_image_urls,
            vec![
                "https://tracker.example/p.gif".to_owned(),
                "https://cdn.example/hero.png".to_owned(),
            ]
        );
    }

    #[test]
    fn normalizes_cid_variants() {
        assert_eq!(
            normalize_cid("cid:<Logo@Example.COM>"),
            Some("logo@example.com".to_owned())
        );
        assert_eq!(
            normalize_cid("cid:logo%40example.com"),
            Some("logo@example.com".to_owned())
        );
        assert_eq!(
            normalize_cid("cid:%3Clogo@example.com%3E"),
            Some("logo@example.com".to_owned())
        );
        assert_eq!(
            normalize_cid("  <IMG-1@host>  "),
            Some("img-1@host".to_owned())
        );
        assert_eq!(normalize_cid("CID:abc123"), Some("abc123".to_owned()));
        assert_eq!(normalize_cid("日本語ロゴ"), Some("日本語ロゴ".to_owned()));
        assert_eq!(normalize_cid("cid:"), None);
        assert_eq!(normalize_cid("cid:bad\nid"), None);
        assert_eq!(normalize_cid("cid:bad%0aid"), None);
    }

    #[test]
    fn handles_multibyte_utf8_attrs_and_css_image_set_nested_url() {
        let html = r#"
            <p style="background-image: image-set(url('https://tracker.example/set1x.png') 1x, url(https://tracker.example/set2x.png) 2x)">Hi</p>
            <img src="cid:logo%40example.com" alt="日本語ロゴ">
        "#;
        let res = sanitize_native_html(html).expect("multibyte sanitize succeeds");
        assert!(res.sanitized_html.contains("alt=\"日本語ロゴ\""));
        assert!(res.sanitized_html.contains("src=\"cid:logo@example.com\""));
        assert_eq!(res.cid_ids, vec!["logo@example.com".to_owned()]);
        assert_eq!(
            res.remote_image_urls,
            vec![
                "https://tracker.example/set1x.png".to_owned(),
                "https://tracker.example/set2x.png".to_owned(),
            ]
        );
    }

    #[test]
    fn strips_css_expression_and_import_preserves_css_comments_and_non_url_cid_alt() {
        let html = r#"
            <p style="@import url('https://tracker.example/imp.css'); width: expression(alert(1)); /* don't; break */ color: #111">Safe</p>
            <img src="cid:logo@example.com" alt="cid:literal-alt" title="cid:literal-title">
        "#;
        let res = sanitize_native_html(html).expect("sanitize succeeds");
        let lower = res.sanitized_html.to_ascii_lowercase();
        assert!(!lower.contains("@import"));
        assert!(!lower.contains("expression("));
        assert!(!lower.contains("tracker.example"));
        assert!(
            lower.contains("color:#111") || lower.contains("color: #111"),
            "expected color:#111 in sanitized HTML, got: {}",
            res.sanitized_html
        );
        assert!(res.sanitized_html.contains("alt=\"cid:literal-alt\""));
        assert!(res.sanitized_html.contains("title=\"cid:literal-title\""));
        assert_eq!(
            res.remote_image_urls,
            vec!["https://tracker.example/imp.css".to_owned()]
        );
    }
}
