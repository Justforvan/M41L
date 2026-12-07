//! Unit tests for Native and Browser Fallback HTML/CSS sanitization.

use std::collections::HashMap;

use super::*;
use crate::RenderError;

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
        vec!["https://cdn.example/hero.png".to_owned()]
    );
    assert_eq!(
        res.stripped_css_remote_urls,
        vec!["https://tracker.example/p.gif".to_owned()]
    );
}

#[test]
fn css_only_remote_url_leaves_renderable_remote_image_urls_empty() {
    let html = r#"
        <div style="background-image: url('https://tracker.example/pixel.gif'); color: #111">
            Hello without img tags
        </div>
    "#;
    let res = sanitize_native_html(html).expect("sanitize succeeds");
    assert!(
        res.remote_image_urls.is_empty(),
        "CSS-only url(...) must not populate renderable remote_image_urls"
    );
    assert_eq!(
        res.stripped_css_remote_urls,
        vec!["https://tracker.example/pixel.gif".to_owned()]
    );
    assert!(!res.sanitized_html.contains("tracker.example"));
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
    assert!(res.remote_image_urls.is_empty());
    assert_eq!(
        res.stripped_css_remote_urls,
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
    assert!(res.remote_image_urls.is_empty());
    assert_eq!(
        res.stripped_css_remote_urls,
        vec!["https://tracker.example/imp.css".to_owned()]
    );
}

#[test]
fn browser_fallback_preserves_safe_style_strips_dangerous_css_inlines_raster_cid_and_wraps_csp() {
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
    assert!(
        lower.contains("<style>"),
        "expected <style> preserved: {doc}"
    );
    assert!(
        lower.contains("color: #222"),
        "expected safe body color: {doc}"
    );
    assert!(
        lower.contains("max-width: 600px"),
        "expected safe max-width: {doc}"
    );
    assert!(
        lower.contains("https://cdn.example/bg.png"),
        "expected https url() preserved: {doc}"
    );
    assert!(
        lower.contains("@media (max-width: 600px)"),
        "expected @media preserved: {doc}"
    );
    assert!(
        lower.contains("color: #444"),
        "expected safe @media rule preserved: {doc}"
    );
    assert!(
        lower.contains("color: #111"),
        "expected safe inline color: {doc}"
    );
    assert!(
        doc.contains("Hello"),
        "literal <style> in attribute must not strip body: {doc}"
    );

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
    assert!(
        lower.contains("color: #555"),
        "commented @media rule must be preserved: {doc}"
    );
    assert!(
        lower.contains("color: #666"),
        "escaped @media rule must be preserved: {doc}"
    );
    assert!(
        lower.contains("https://cdn.example/hi.webp"),
        "valid https image-set() with type() must be preserved: {doc}"
    );
    assert!(
        !lower.contains("position:"),
        "commented/escaped/-webkit-sticky position must be stripped: {doc}"
    );
    assert!(
        !lower.contains("behavior:"),
        "escaped behavior must be stripped: {doc}"
    );
    assert!(
        !lower.contains("svg+xml"),
        "bare quoted data:image/svg+xml in image-set must be stripped: {doc}"
    );
    assert!(
        !lower.contains("javascript:"),
        "bare quoted javascript: in -webkit-image-set must be stripped: {doc}"
    );
    assert!(!lower.contains("x.htc") && !lower.contains("y.htc"));

    // Native inline style also strips hex-escaped properties.
    let native = sanitize_native_html(
        r#"<p style="behavi\6fr: url(https://tracker.example/b.htc); pos\69tion: fixed; color: #111">Ok</p>"#,
    )
    .expect("native ok");
    assert!(
        !native
            .sanitized_html
            .to_ascii_lowercase()
            .contains("behavior")
    );
    assert!(
        !native
            .sanitized_html
            .to_ascii_lowercase()
            .contains("position")
    );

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
    assert!(
        !deep_doc.contains("calc("),
        "over-nested token block must be rejected"
    );
}
