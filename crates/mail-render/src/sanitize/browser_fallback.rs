//! Browser Fallback HTML sanitization profile (`<style>`-preserving, CSP-hardened, raster-`cid:` inlining).

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use ammonia::{Builder, UrlRelative};

use super::css::{sanitize_browser_fallback_declarations, sanitize_browser_fallback_stylesheet};
use super::{
    BROWSER_FALLBACK_CSP, MAX_RAW_HTML_BYTES, extract_remote_http_url, find_ascii_case_insensitive,
    has_cid_prefix, normalize_cid, raster_image_mime,
};
use crate::RenderError;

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
/// - Inlines raster-only `cid:` blobs (`PNG`/`JPEG`/`GIF`/`WebP`/`BMP`, never `svg+xml`) as
///   base64 `data:` URIs.
pub fn sanitize_browser_fallback_html(
    raw_html: &str,
    cid_blobs: &HashMap<String, Vec<u8>>,
) -> Result<String, RenderError> {
    if raw_html.len() > MAX_RAW_HTML_BYTES {
        return Err(RenderError::BodyTooLarge {
            limit_bytes: MAX_RAW_HTML_BYTES,
        });
    }

    // Pre-normalize CID map and keep only verified raster (`PNG`/`JPEG`/`GIF`/`WebP`/`BMP`) blobs.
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
            let next_lt = bytes[i..]
                .iter()
                .position(|&b| b == b'<')
                .map_or(bytes.len(), |p| i + p);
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
