//! Native zero-JS HTML sanitization profile (`ammonia 4.2.5` + `cssparser 0.38.0`).

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use ammonia::{Builder, UrlRelative};

use super::css::sanitize_inline_style;
use super::{
    MAX_RAW_HTML_BYTES, REMOTE_IMG_PLACEHOLDER_PREFIX, extract_remote_http_url, has_cid_prefix,
    normalize_cid, push_unique,
};
use crate::RenderError;

/// Output of the Native zero-JS HTML sanitization pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SanitizeNativeResult {
    pub sanitized_html: String,
    /// Renderable remote `<img src="http/https">` URLs bound to `m41-remote-img:<idx>` placeholders.
    pub remote_image_urls: Vec<String>,
    /// Remote `http`/`https` URLs stripped from inline CSS `url(...)` / `image-set(...)` / `@import`
    /// declarations (never rendered in Tier 1 HTML).
    pub stripped_css_remote_urls: Vec<String>,
    pub cid_ids: Vec<String>,
}

/// Sanitizes untrusted HTML using the Native zero-JS profile.
///
/// - Rejects payloads exceeding [`MAX_RAW_HTML_BYTES`] (`5 MB`).
/// - Strips `<script>`, `<style>`, `<iframe>`, `<object>`, `<embed>`, `<form>`, `<input>`,
///   `<button>`, `<meta>`, `<base>`, `<link>`, `<svg>`, `<math>`, `srcset`, `ping`, and raw
///   `background` attributes.
/// - Allows `cid:` strictly on `<img src>` via `attribute_filter` and collects normalized CIDs.
/// - Blocks and extracts renderable remote `http`/`https` `<img src>` URLs into
///   `remote_image_urls` and stripped inline CSS `url(...)` URLs into `stripped_css_remote_urls`
///   with zero outbound network requests.
/// - Sanitizes inline `style` attributes with `cssparser` (stripping `@import`, `position: fixed`,
///   `behavior`, `-moz-binding`, `expression`, and `url(...)`) plus `ammonia::filter_style_properties`.
pub fn sanitize_native_html(raw_html: &str) -> Result<SanitizeNativeResult, RenderError> {
    if raw_html.len() > MAX_RAW_HTML_BYTES {
        return Err(RenderError::BodyTooLarge {
            limit_bytes: MAX_RAW_HTML_BYTES,
        });
    }

    let remote_urls = Arc::new(Mutex::new(Vec::<String>::new()));
    let css_remote_urls = Arc::new(Mutex::new(Vec::<String>::new()));
    let cid_ids = Arc::new(Mutex::new(Vec::<String>::new()));

    let remote_urls_cb = Arc::clone(&remote_urls);
    let css_remote_urls_cb = Arc::clone(&css_remote_urls);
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
                && let Ok(mut guard) = css_remote_urls_cb.lock()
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
    let stripped_css_remote_urls = css_remote_urls
        .lock()
        .map(|g| g.clone())
        .unwrap_or_default();
    let cid_ids = cid_ids.lock().map(|g| g.clone()).unwrap_or_default();

    Ok(SanitizeNativeResult {
        sanitized_html,
        remote_image_urls,
        stripped_css_remote_urls,
        cid_ids,
    })
}
