//! Zero-JS Native HTML sanitization profile (`ammonia 4.2.5` + `cssparser 0.38.0`).
//!
//! Enforces the 5 MB raw HTML cap, `UrlRelative::Deny`, `http`/`https`/`mailto` URL schemes,
//! `cid:` strictly on `<img src>` via `attribute_filter`, dangerous tag/attribute/CSS stripping,
//! and remote `http`/`https` image URL extraction & blocking with zero outbound network calls.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use ammonia::{Builder, UrlRelative};
use cssparser::{Parser, Token};
use url::Url;

use crate::RenderError;

/// Maximum raw HTML payload accepted by the sanitizer (5 MB).
pub const MAX_RAW_HTML_BYTES: usize = 5 * 1024 * 1024;

/// Maximum nesting depth permitted when sanitizing CSS rules and token blocks.
const MAX_CSS_DEPTH: usize = 32;

/// Inert placeholder prefix emitted in Native `sanitized_html` for blocked remote `<img src>`
/// attributes so `sanitized_html` contains zero remote hostnames while `parse_semantic_document`
/// can resolve each `<img>` back to its exact pre-redirect URL in `remote_image_urls`.
pub const REMOTE_IMG_PLACEHOLDER_PREFIX: &str = "m41-remote-img:";

/// Deny-by-default Content-Security-Policy embedded in Browser Fallback HTML snapshots.
pub const BROWSER_FALLBACK_CSP: &str = "default-src 'none'; script-src 'none'; object-src 'none'; frame-src 'none'; child-src 'none'; worker-src 'none'; connect-src 'none'; media-src 'none'; form-action 'none'; base-uri 'none'; style-src 'unsafe-inline'; img-src https: http: data:; font-src data:";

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
                let idx = push_unique(&mut guard, remote);
                // Emit an inert indexed placeholder so `sanitized_html` contains zero remote
                // hostnames while Tier 1 DOM parsing can bind each `<img>` to its pre-redirect URL.
                return Some(Cow::Owned(format!("{REMOTE_IMG_PLACEHOLDER_PREFIX}{idx}")));
            }
            // Block all other non-cid `<img src>` in the DOM.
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
        let Some(prop) = parse_css_ident_lower(prop_raw) else {
            continue;
        };
        let val = val_raw.trim();
        if val.is_empty() {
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

/// Parses the first CSS identifier token (skipping comments/whitespace and decoding CSS hex
/// escapes) and returns it ASCII-lowercased.
fn parse_css_ident_lower(input: &str) -> Option<String> {
    let mut parser = Parser::new(input);
    match parser.next() {
        Ok(Token::Ident(ident)) => Some(ident.to_ascii_lowercase()),
        _ => None,
    }
}

/// Scans a CSS fragment with `cssparser 0.38.0`, extracting any `http`/`https` URLs from
/// `url(...)` tokens/functions and returning `true` if any `url(...)`, `expression(...)`,
/// `@import`, or bad URL token was encountered.
fn extract_urls_from_css_fragment(fragment: &str, out_urls: &mut Vec<String>) -> bool {
    let mut parser = Parser::new(fragment);
    scan_css_tokens(&mut parser, out_urls, 0)
}

fn scan_css_tokens(parser: &mut Parser<'_>, out_urls: &mut Vec<String>, depth: usize) -> bool {
    if depth > MAX_CSS_DEPTH {
        return true;
    }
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
                    } else if scan_css_tokens(nested, out_urls, depth + 1) {
                        found_unsafe = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let _ = parser.parse_nested_block(|nested| {
                    if scan_css_tokens(nested, out_urls, depth + 1) {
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

fn push_unique(vec: &mut Vec<String>, item: String) -> usize {
    if let Some(idx) = vec.iter().position(|existing| existing == &item) {
        idx
    } else {
        vec.push(item);
        vec.len() - 1
    }
}

/// Detects strictly allowed raster image MIME types (`PNG`, `JPEG`, `GIF`, `WebP`) by magic bytes.
///
/// Rejects SVG (`image/svg+xml`, `<svg`, `<?xml`), BMP, and all other non-raster payloads.
pub fn raster_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return Some("image/png");
    }
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Sanitizes untrusted HTML using the Browser Fallback profile:
///
/// - Enforces [`MAX_RAW_HTML_BYTES`] (`5 MB`).
/// - Uses `ammonia` with `rm_clean_content_tags(["style"])` + `add_tags(["style"])` and
///   explicitly omits `filter_style_properties` (preventing `ammonia 4.2.1+` panics).
/// - Strips `<script>`, `<iframe>`, `<object>`, `<embed>`, `<form>`, `<input>`, `<button>`,
///   `<meta>`, `<base>`, `<link>`, `<svg>`, `<math>`, event handlers, `srcset`, `ping`, and
///   raw `background` attributes.
/// - Sanitizes `<style>` blocks and inline `style` attributes via `cssparser` (stripping
///   `@import`, `</style>`, `position: fixed`/`sticky`, `behavior`/`-moz-binding`/`expression`,
///   and any non-`http`/`https` `url(...)`).
/// - Inlines raster-only `cid:` blobs (`PNG`/`JPEG`/`GIF`/`WebP`, never `svg+xml`) as base64
///   `data:` URIs.
pub fn sanitize_browser_fallback_html(
    raw_html: &str,
    cid_blobs: &HashMap<String, Vec<u8>>,
) -> Result<String, RenderError> {
    if raw_html.len() > MAX_RAW_HTML_BYTES {
        return Err(RenderError::BodyTooLarge {
            limit_bytes: MAX_RAW_HTML_BYTES,
        });
    }

    // Pre-normalize CID map and keep only verified raster (`PNG`/`JPEG`/`GIF`/`WebP`) blobs.
    let mut safe_cid_data_uris: HashMap<String, String> = HashMap::new();
    for (raw_cid, bytes) in cid_blobs {
        if let Some(norm) = normalize_cid(raw_cid)
            && let Some(mime) = raster_image_mime(bytes)
        {
            let b64 = encode_base64(bytes);
            safe_cid_data_uris.insert(norm, format!("data:{mime};base64,{b64}"));
        }
    }
    let cid_map = Arc::new(safe_cid_data_uris);
    let cid_map_cb = Arc::clone(&cid_map);

    let mut builder = Builder::default();

    // Preserve `<style>` for complex commercial HTML layouts; omit `filter_style_properties`
    // because `ammonia 4.2.1+` panics if combined with allowing `<style>`.
    builder.rm_clean_content_tags(["style"]);
    builder.add_tags(["style"]);

    builder.rm_tags([
        "script", "iframe", "object", "embed", "form", "input", "button", "meta", "base", "link",
        "svg", "math", "textarea", "select", "option", "audio", "video", "source", "picture",
        "canvas", "noscript", "template",
    ]);
    builder.add_clean_content_tags([
        "script", "iframe", "object", "embed", "svg", "math", "noscript", "template",
    ]);

    builder.rm_generic_attributes(["ping", "background", "srcset"]);
    builder.rm_tag_attributes("a", ["ping"]);
    builder.rm_tag_attributes("img", ["srcset", "sizes", "loading", "usemap", "ismap"]);
    builder.rm_tag_attributes("table", ["background"]);
    builder.rm_tag_attributes("td", ["background"]);
    builder.rm_tag_attributes("th", ["background"]);
    builder.rm_tag_attributes("tr", ["background"]);
    builder.rm_tag_attributes("body", ["background"]);

    builder.add_generic_attributes(["style"]);
    builder.url_relative(UrlRelative::Deny);
    builder.url_schemes(HashSet::from(["http", "https", "mailto", "cid"]));

    builder.attribute_filter(move |element, attribute, value| {
        if attribute.eq_ignore_ascii_case("style") {
            let cleaned = sanitize_browser_fallback_declarations(value);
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
                return cid_map_cb.get(&norm).cloned().map(Cow::Owned);
            }
            if let Some(remote) = extract_remote_http_url(trimmed) {
                return Some(Cow::Owned(remote));
            }
            return None;
        }

        if matches!(
            attribute.to_ascii_lowercase().as_str(),
            "href" | "src" | "action" | "formaction" | "poster" | "cite" | "longdesc" | "usemap"
        ) && has_cid_prefix(value.trim())
        {
            return None;
        }

        Some(Cow::Borrowed(value))
    });

    let cleaned = builder.clean(raw_html).to_string();
    Ok(sanitize_style_blocks_in_html(&cleaned))
}

/// Builds a complete UTF-8 HTML5 Browser Fallback document with `<meta name="referrer" content="no-referrer">`
/// and the deny-by-default [`BROWSER_FALLBACK_CSP`].
pub fn build_browser_fallback_html(
    raw_html: &str,
    cid_blobs: &HashMap<String, Vec<u8>>,
) -> Result<String, RenderError> {
    let body = sanitize_browser_fallback_html(raw_html, cid_blobs)?;
    Ok(format!(
        "<!DOCTYPE html>\n\
<html lang=\"en\">\n\
<head>\n\
<meta charset=\"utf-8\">\n\
<meta name=\"referrer\" content=\"no-referrer\">\n\
<meta http-equiv=\"Content-Security-Policy\" content=\"{BROWSER_FALLBACK_CSP}\">\n\
<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
<title>Message</title>\n\
</head>\n\
<body>\n\
{body}\n\
</body>\n\
</html>\n"
    ))
}

fn sanitize_style_blocks_in_html(html: &str) -> String {
    let bytes = html.as_bytes();
    let mut out = String::with_capacity(html.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            let next_lt = bytes[i..].iter().position(|&b| b == b'<').map_or(bytes.len(), |p| i + p);
            out.push_str(&html[i..next_lt]);
            i = next_lt;
            continue;
        }

        // Advance through this HTML tag while skipping single/double-quoted attribute values so
        // literal `<style>` inside attributes (e.g. `<p title="<style>">`) is never matched.
        let tag_start = i;
        let mut j = i + 1;
        let mut quote: Option<u8> = None;
        while j < bytes.len() {
            let b = bytes[j];
            if let Some(q) = quote {
                if b == q {
                    quote = None;
                }
            } else if b == b'"' || b == b'\'' {
                quote = Some(b);
            } else if b == b'>' {
                j += 1;
                break;
            }
            j += 1;
        }

        let tag_slice = &html[tag_start..j];
        let is_style_open = tag_slice.len() >= 7
            && tag_slice.as_bytes()[..6].eq_ignore_ascii_case(b"<style")
            && matches!(
                tag_slice.as_bytes()[6],
                b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n'
            );

        out.push_str(tag_slice);
        i = j;

        if is_style_open {
            let body_start = &html[i..];
            let (css_raw, consumed) = match find_ascii_case_insensitive(body_start, "</style>") {
                Some(close_idx) => (&body_start[..close_idx], close_idx + 8),
                None => (body_start, body_start.len()),
            };
            let sanitized_css = sanitize_browser_fallback_stylesheet(css_raw, 0);
            out.push_str(&sanitized_css);
            out.push_str("</style>");
            i += consumed;
        }
    }

    out
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len())
        .position(|w| w.eq_ignore_ascii_case(n))
}

/// Sanitizes a `<style>` stylesheet for Browser Fallback using `cssparser 0.38.0`.
///
/// Strips `@import`, `</style>` breakouts, `position: fixed`/`sticky`, `behavior`/`-moz-binding`,
/// `expression(...)`, and any declaration containing a non-`http`/`https` `url(...)`.
fn sanitize_browser_fallback_stylesheet(raw_css: &str, depth: usize) -> String {
    if depth > MAX_CSS_DEPTH {
        return String::new();
    }
    let mut out = String::new();
    let bytes = raw_css.as_bytes();
    let mut i = 0;
    let mut stmt_start = 0;

    while i < bytes.len() {
        // Skip comments at top level.
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        // Skip quoted strings at top level.
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match bytes[i] {
            b';' => {
                // Top-level statement (e.g. `@import ...;`, `@charset ...;`): strip all.
                i += 1;
                stmt_start = i;
            }
            b'{' => {
                let prelude = strip_leading_css_comments(&raw_css[stmt_start..i]).trim();
                let block_start = i + 1;
                let block_end = find_matching_brace(bytes, block_start);
                let body = &raw_css[block_start..block_end];
                i = (block_end + 1).min(bytes.len());
                stmt_start = i;

                if prelude.is_empty()
                    || find_ascii_case_insensitive(prelude, "</style").is_some()
                    || css_fragment_has_unsafe_browser_fallback_token(prelude)
                {
                    continue;
                }

                if prelude.starts_with('@') {
                    let at_name = {
                        let mut p = Parser::new(prelude);
                        match p.next() {
                            Ok(Token::AtKeyword(kw)) => kw.to_ascii_lowercase(),
                            _ => String::new(),
                        }
                    };
                    if at_name == "import" {
                        continue;
                    }
                    let sanitized_body = if matches!(
                        at_name.as_str(),
                        "media" | "supports" | "layer" | "container" | "keyframes" | "-webkit-keyframes"
                    ) {
                        sanitize_browser_fallback_stylesheet(body, depth + 1)
                    } else {
                        sanitize_browser_fallback_declarations(body)
                    };
                    if !sanitized_body.is_empty() {
                        out.push_str(prelude);
                        out.push_str(" { ");
                        out.push_str(&sanitized_body);
                        out.push_str(" }\n");
                    }
                } else {
                    let sanitized_decls = sanitize_browser_fallback_declarations(body);
                    if !sanitized_decls.is_empty() {
                        out.push_str(prelude);
                        out.push_str(" { ");
                        out.push_str(&sanitized_decls);
                        out.push_str(" }\n");
                    }
                }
            }
            _ => i += 1,
        }
    }

    // Defense in depth: never allow `</` to break out of `<style>...</style>`.
    out.replace("</", "<\\/")
}

fn find_matching_brace(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    let mut depth = 1usize;
    while i < bytes.len() {
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let q = bytes[i];
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(bytes.len());
                    continue;
                }
                if bytes[i] == q {
                    i += 1;
                    break;
                }
                i += 1;
            }
            continue;
        }
        match bytes[i] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return i;
                }
            }
            _ => {}
        }
        i += 1;
    }
    bytes.len()
}

/// Sanitizes CSS declarations for Browser Fallback (both inline `style="..."` and rule bodies).
///
/// Strips `@import`, `</style>`, `position: fixed`/`sticky`, `behavior`, `-moz-binding`,
/// `expression(...)`, and any `url(...)` whose scheme is not `http`/`https`.
fn sanitize_browser_fallback_declarations(raw_decls: &str) -> String {
    let mut safe_decls = Vec::new();

    for decl_slice in split_css_declarations(raw_decls) {
        let decl_trimmed = strip_leading_css_comments(decl_slice);
        if decl_trimmed.is_empty() || decl_trimmed.starts_with('@') {
            continue;
        }
        if find_ascii_case_insensitive(decl_trimmed, "</style").is_some() {
            continue;
        }

        let Some((prop_raw, val_raw)) = decl_trimmed.split_once(':') else {
            continue;
        };
        let Some(prop) = parse_css_ident_lower(prop_raw) else {
            continue;
        };
        let val = val_raw.trim();
        if val.is_empty() {
            continue;
        }
        if matches!(prop.as_str(), "behavior" | "-moz-binding") {
            continue;
        }
        if prop == "position"
            && matches!(
                parse_css_ident_lower(val).as_deref(),
                Some("fixed" | "sticky" | "-webkit-sticky")
            )
        {
            continue;
        }
        if css_fragment_has_unsafe_browser_fallback_token(val) {
            continue;
        }

        safe_decls.push(format!("{prop}: {val}"));
    }

    safe_decls.join("; ")
}

/// Returns `true` if a CSS fragment contains `@import`, `expression(...)`, `BadUrl`, or any
/// `url(...)` whose URL is not a valid `http://` or `https://` URL.
fn css_fragment_has_unsafe_browser_fallback_token(fragment: &str) -> bool {
    let mut parser = Parser::new(fragment);
    scan_browser_fallback_css_tokens(&mut parser, 0)
}

fn scan_browser_fallback_css_tokens(parser: &mut Parser<'_>, depth: usize) -> bool {
    if depth > MAX_CSS_DEPTH {
        return true;
    }
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::UnquotedUrl(u) => {
                if extract_remote_http_url(u.as_ref()).is_none() {
                    return true;
                }
            }
            Token::BadUrl(_) => return true,
            Token::AtKeyword(kw) if kw.eq_ignore_ascii_case("import") => return true,
            Token::Function(name) => {
                if name.eq_ignore_ascii_case("expression") {
                    return true;
                }
                if name.eq_ignore_ascii_case("url") {
                    let mut valid_http_url = false;
                    let mut unsafe_inside = false;
                    let _ = parser.parse_nested_block(|nested| {
                        while let Ok(inner) = nested.next() {
                            match inner {
                                Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                                    if extract_remote_http_url(s.as_ref()).is_some() {
                                        valid_http_url = true;
                                    } else {
                                        unsafe_inside = true;
                                    }
                                }
                                Token::BadUrl(_) | Token::BadString(_) => {
                                    unsafe_inside = true;
                                }
                                _ => {}
                            }
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_inside || !valid_http_url {
                        return true;
                    }
                } else if name.eq_ignore_ascii_case("image-set")
                    || name.eq_ignore_ascii_case("-webkit-image-set")
                {
                    let mut unsafe_nested = false;
                    let _ = parser.parse_nested_block(|nested| {
                        if scan_browser_fallback_image_set_tokens(nested, depth + 1) {
                            unsafe_nested = true;
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_nested {
                        return true;
                    }
                } else {
                    let mut unsafe_nested = false;
                    let _ = parser.parse_nested_block(|nested| {
                        if scan_browser_fallback_css_tokens(nested, depth + 1) {
                            unsafe_nested = true;
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_nested {
                        return true;
                    }
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let mut unsafe_nested = false;
                let _ = parser.parse_nested_block(|nested| {
                    if scan_browser_fallback_css_tokens(nested, depth + 1) {
                        unsafe_nested = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
                if unsafe_nested {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Scans the argument list of `image-set(...)` / `-webkit-image-set(...)`, where bare quoted
/// strings are treated as image URLs by CSS Images Level 4 and must be `http://` or `https://`.
fn scan_browser_fallback_image_set_tokens(parser: &mut Parser<'_>, depth: usize) -> bool {
    if depth > MAX_CSS_DEPTH {
        return true;
    }
    while let Ok(token) = parser.next_including_whitespace() {
        match token {
            Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                if extract_remote_http_url(s.as_ref()).is_none() {
                    return true;
                }
            }
            Token::BadUrl(_) | Token::BadString(_) => return true,
            Token::AtKeyword(kw) if kw.eq_ignore_ascii_case("import") => return true,
            Token::Function(name) => {
                if name.eq_ignore_ascii_case("expression") {
                    return true;
                }
                if name.eq_ignore_ascii_case("url") {
                    let mut valid_http_url = false;
                    let mut unsafe_inside = false;
                    let _ = parser.parse_nested_block(|nested| {
                        while let Ok(inner) = nested.next() {
                            match inner {
                                Token::QuotedString(s) | Token::UnquotedUrl(s) => {
                                    if extract_remote_http_url(s.as_ref()).is_some() {
                                        valid_http_url = true;
                                    } else {
                                        unsafe_inside = true;
                                    }
                                }
                                Token::BadUrl(_) | Token::BadString(_) => {
                                    unsafe_inside = true;
                                }
                                _ => {}
                            }
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_inside || !valid_http_url {
                        return true;
                    }
                } else {
                    let mut unsafe_nested = false;
                    let _ = parser.parse_nested_block(|nested| {
                        if scan_browser_fallback_css_tokens(nested, depth + 1) {
                            unsafe_nested = true;
                        }
                        Ok::<_, cssparser::ParseError<()>>(())
                    });
                    if unsafe_nested {
                        return true;
                    }
                }
            }
            Token::ParenthesisBlock | Token::SquareBracketBlock | Token::CurlyBracketBlock => {
                let mut unsafe_nested = false;
                let _ = parser.parse_nested_block(|nested| {
                    if scan_browser_fallback_css_tokens(nested, depth + 1) {
                        unsafe_nested = true;
                    }
                    Ok::<_, cssparser::ParseError<()>>(())
                });
                if unsafe_nested {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Minimal RFC 4648 standard base64 encoder (keeps `mail-render` zero-extra-dep).
fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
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

    #[test]
    fn browser_fallback_preserves_safe_style_strips_dangerous_css_inlines_raster_cid_and_wraps_csp()
    {
        let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2, 3, 4];
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script>alert(1)</script></svg>".to_vec();
        let mut cids = HashMap::new();
        cids.insert("<Logo@Example>".to_owned(), png);
        cids.insert("evil-svg".to_owned(), svg);

        let html = r#"
            <html>
              <head>
                <script>alert('xss')</script>
                <style>
                  @import url("https://evil.test/steal.css");
                  body { color: #222; position: fixed; background-image: url(javascript:alert(1)); }
                  .card { max-width: 600px; background-image: url("https://cdn.example/bg.png"); behavior: url(x.htc); }
                  @media (max-width: 600px) {
                    .responsive { color: #444; }
                    .evil-media { position: fixed; background-image: image-set(url(javascript:alert(5))); }
                  }
                </style>
                <style>.break { content: "</style><script>alert(2)</script>"; color: #333; }</style>
              </head>
              <body>
                <p title="<style>" onclick="alert(3)" style="color: #111; position: fixed; width: expression(alert(4)); background: url(data:image/svg+xml,evil)">Hello</p>
                <img src="cid:<Logo@Example>" alt="Logo">
                <img src="cid:evil-svg" alt="SVG">
                <img src="https://cdn.example/photo.jpg" alt="Photo">
              </body>
            </html>
        "#;

        let doc = build_browser_fallback_html(html, &cids).expect("browser fallback succeeds");
        let lower = doc.to_ascii_lowercase();

        assert!(doc.starts_with("<!DOCTYPE html>"));
        assert!(doc.contains("<meta charset=\"utf-8\">"));
        assert!(doc.contains("<meta name=\"referrer\" content=\"no-referrer\">"));
        assert!(doc.contains(BROWSER_FALLBACK_CSP));

        // Safe layout CSS and `@media` preserved without ammonia panic.
        assert!(lower.contains("<style>"), "expected <style> preserved: {doc}");
        assert!(lower.contains("color: #222"), "expected safe body color: {doc}");
        assert!(lower.contains("max-width: 600px"), "expected safe max-width: {doc}");
        assert!(lower.contains("https://cdn.example/bg.png"), "expected https url() preserved: {doc}");
        assert!(lower.contains("@media (max-width: 600px)"), "expected @media preserved: {doc}");
        assert!(lower.contains("color: #444"), "expected safe @media rule preserved: {doc}");
        assert!(lower.contains("color: #111"), "expected safe inline color: {doc}");
        assert!(doc.contains("Hello"), "literal <style> in attribute must not strip body: {doc}");

        // Dangerous tags/attributes/CSS stripped.
        for forbidden in [
            "<script",
            "alert(",
            "onclick",
            "@import",
            "position: fixed",
            "javascript:",
            "image-set(",
            "behavior:",
            "expression(",
            "svg+xml",
            "data:image/svg",
        ] {
            assert!(
                !lower.contains(forbidden),
                "browser fallback must not contain {forbidden:?}; got:\n{doc}"
            );
        }

        // Raster PNG cid inlined as base64 data URI; SVG cid omitted; remote https img allowed.
        assert!(
            doc.contains("src=\"data:image/png;base64,iVBORw0KGgoBAgME\""),
            "expected base64 PNG data URI in:\n{doc}"
        );
        assert!(
            doc.contains("src=\"https://cdn.example/photo.jpg\""),
            "expected remote https img preserved in:\n{doc}"
        );
    }

    #[test]
    fn browser_fallback_blocks_comment_and_hex_escape_css_bypasses_and_deep_nesting() {
        // Commented & hex-escaped property/value bypasses, -webkit-sticky, bare quoted image-set(),
        // and commented/escaped @media preludes in both <style> and inline style.
        let html = r#"
            <style>
              .a { position: /*x*/ fixed; color: #111; }
              .b { position: f\69xed; behavi\6fr: url(https://cdn.example/x.htc); pos\69tion: sticky; }
              .c { position: -webkit-sticky; background-image: image-set("data:image/svg+xml,evil" 1x); }
              .d { background-image: -webkit-image-set("javascript:alert(1)" 1x); }
              .e { background-image: image-set("https://cdn.example/hi.webp" type("image/webp")); }
              @media/*c*/(max-width: 600px) { .m1 { color: #555; } }
              @m\65 dia screen { .m2 { color: #666; } }
            </style>
            <p style="position: /*x*/ fixed; position: f\69xed; position: -webkit-sticky; behavi\6fr: url(https://cdn.example/y.htc); color: #222">Safe</p>
        "#;
        let doc = build_browser_fallback_html(html, &HashMap::new()).expect("fallback ok");
        let lower = doc.to_ascii_lowercase();
        assert!(lower.contains("color: #111"));
        assert!(lower.contains("color: #222"));
        assert!(lower.contains("color: #555"), "commented @media rule must be preserved: {doc}");
        assert!(lower.contains("color: #666"), "escaped @media rule must be preserved: {doc}");
        assert!(
            lower.contains("https://cdn.example/hi.webp"),
            "valid https image-set() with type() must be preserved: {doc}"
        );
        assert!(!lower.contains("position:"), "commented/escaped/-webkit-sticky position must be stripped: {doc}");
        assert!(!lower.contains("behavior:"), "escaped behavior must be stripped: {doc}");
        assert!(!lower.contains("svg+xml"), "bare quoted data:image/svg+xml in image-set must be stripped: {doc}");
        assert!(!lower.contains("javascript:"), "bare quoted javascript: in -webkit-image-set must be stripped: {doc}");
        assert!(!lower.contains("x.htc") && !lower.contains("y.htc"));

        // Native inline style also strips hex-escaped properties.
        let native = sanitize_native_html(
            r#"<p style="behavi\6fr: url(https://tracker.example/b.htc); pos\69tion: fixed; color: #111">Ok</p>"#,
        )
        .expect("native ok");
        assert!(!native.sanitized_html.to_ascii_lowercase().contains("behavior"));
        assert!(!native.sanitized_html.to_ascii_lowercase().contains("position"));

        // Deeply nested @media and parentheses (> MAX_CSS_DEPTH) terminate safely without stack overflow.
        let mut deep_media = String::from("<style>");
        for _ in 0..100 {
            deep_media.push_str("@media all { ");
        }
        deep_media.push_str(".x { color: red; }");
        for _ in 0..100 {
            deep_media.push_str(" }");
        }
        deep_media.push_str(".y { width: calc(");
        for _ in 0..100 {
            deep_media.push('(');
        }
        deep_media.push_str("1px");
        for _ in 0..100 {
            deep_media.push(')');
        }
        deep_media.push_str("); color: #333; }</style><p>Survived</p>");

        let deep_doc = build_browser_fallback_html(&deep_media, &HashMap::new())
            .expect("deep css must not panic or overflow");
        assert!(deep_doc.contains("Survived"));
        assert!(deep_doc.contains("color: #333"));
        assert!(!deep_doc.contains("calc("), "over-nested token block must be rejected");
    }
}
