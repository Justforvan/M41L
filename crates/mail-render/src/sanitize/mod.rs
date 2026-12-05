//! Zero-JS Native and CSP-hardened Browser Fallback HTML sanitization profiles
//! (`ammonia 4.2.5` + `cssparser 0.38.0`).
//!
//! Enforces the 5 MB raw HTML cap, `UrlRelative::Deny`, `http`/`https`/`mailto` URL schemes,
//! `cid:` strictly on `<img src>` via `attribute_filter`, dangerous tag/attribute/CSS stripping,
//! and remote `http`/`https` image URL extraction & blocking with zero outbound network calls.

mod browser_fallback;
mod css;
mod native;
#[cfg(test)]
mod tests;

use std::borrow::Cow;

use url::Url;

pub use self::browser_fallback::{build_browser_fallback_html, sanitize_browser_fallback_html};
pub use self::native::{SanitizeNativeResult, sanitize_native_html};

/// Maximum raw HTML payload accepted by the sanitizer (5 MB).
pub const MAX_RAW_HTML_BYTES: usize = 5 * 1024 * 1024;

/// Maximum nesting depth permitted when sanitizing CSS rules and token blocks.
pub(super) const MAX_CSS_DEPTH: usize = 32;

/// Inert placeholder prefix emitted in Native `sanitized_html` for blocked remote `<img src>`
/// attributes so `sanitized_html` contains zero remote hostnames while `parse_semantic_document`
/// can resolve each `<img>` back to its exact pre-redirect URL in `remote_image_urls`.
pub const REMOTE_IMG_PLACEHOLDER_PREFIX: &str = "m41-remote-img:";

/// Deny-by-default Content-Security-Policy embedded in Browser Fallback HTML snapshots.
pub const BROWSER_FALLBACK_CSP: &str = "default-src 'none'; script-src 'none'; object-src 'none'; frame-src 'none'; child-src 'none'; worker-src 'none'; connect-src 'none'; media-src 'none'; form-action 'none'; base-uri 'none'; style-src 'unsafe-inline'; img-src https: http: data:; font-src data:";

pub(super) fn has_cid_prefix(s: &str) -> bool {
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

pub(super) fn extract_remote_http_url(raw: &str) -> Option<String> {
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

pub(super) fn push_unique(vec: &mut Vec<String>, item: String) -> usize {
    if let Some(idx) = vec.iter().position(|existing| existing == &item) {
        idx
    } else {
        vec.push(item);
        vec.len() - 1
    }
}

pub(super) fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len())
        .position(|w| w.eq_ignore_ascii_case(n))
}

/// Detects strictly allowed raster image MIME types (`PNG`, `JPEG`, `GIF`, `WebP`, `BMP`) by magic
/// bytes.
///
/// Rejects SVG (`image/svg+xml`, `<svg`, `<?xml`) and all other non-raster payloads.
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
    if bytes.len() >= 14 && bytes.starts_with(b"BM") {
        return Some("image/bmp");
    }
    None
}
