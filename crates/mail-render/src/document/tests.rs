//! Unit tests for `mail_render::document` raster validation, DoS caps, and semantic extraction.

use std::collections::HashMap;

use super::*;

const PNG_HEADER: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
const JPEG_HEADER: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0];
const GIF_HEADER: &[u8] = b"GIF89a\x01\x00";
const WEBP_HEADER: &[u8] = b"RIFF\x24\x00\x00\x00WEBP";
const BMP_HEADER: &[u8] = b"BM\x36\x00\x00\x00\x00\x00\x00\x00\x36\x00\x00\x00";

#[test]
fn raster_magic_validator_accepts_raster_and_rejects_svg() {
    assert!(is_safe_raster_image(PNG_HEADER));
    assert!(is_safe_raster_image(JPEG_HEADER));
    assert!(is_safe_raster_image(GIF_HEADER));
    assert!(is_safe_raster_image(WEBP_HEADER));
    assert!(is_safe_raster_image(BMP_HEADER));

    assert!(!is_safe_raster_image(b""));
    assert!(!is_safe_raster_image(
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"
    ));
    assert!(!is_safe_raster_image(
        b"<?xml version='1.0'?><svg><script>alert(1)</script></svg>"
    ));
    assert!(!is_safe_raster_image(b"BM")); // too short for BMP header
    assert!(!is_safe_raster_image(b"plain text bytes"));
}

#[test]
fn rejects_dom_depth_exceeding_128() {
    let mut html = String::new();
    for _ in 0..140 {
        html.push_str("<div>");
    }
    html.push_str("deep");
    for _ in 0..140 {
        html.push_str("</div>");
    }
    let prepared = prepare_email(&html, None).expect("sanitize succeeds");
    let err = EmailDocumentSession::from_prepared(prepared, RenderTheme::default())
        .expect_err("depth > 128 must fail");
    assert_eq!(err, RenderError::RenderFailed("dom_depth_exceeded"));
}

#[test]
fn rejects_dom_node_count_exceeding_50000() {
    let mut html = String::with_capacity(50_050 * 8);
    for _ in 0..50_050 {
        html.push_str("<span>a</span>");
    }
    let prepared = prepare_email(&html, None).expect("sanitize succeeds");
    let err = EmailDocumentSession::from_prepared(prepared, RenderTheme::default())
        .expect_err("node count > 50,000 must fail");
    assert_eq!(err, RenderError::RenderFailed("dom_node_count_exceeded"));
}

#[test]
fn builds_semantic_document_and_filters_cid_blobs() {
    let html = r#"
        <h1>Quarterly Update</h1>
        <p>Hello <strong>team</strong>, see <a href="https://example.com/report">report</a>.</p>
        <img src="cid:<Logo@Example.com>" alt="Company logo">
        <img src="cid:evil-svg" alt="SVG icon">
        <ul><li>Item one</li><li>Item two</li></ul>
    "#;
    let prepared = prepare_email(html, None).expect("prepare succeeds");
    assert!(prepared.plain_fallback.contains("Quarterly Update"));
    assert_eq!(
        prepared.cid_ids,
        vec!["logo@example.com".to_owned(), "evil-svg".to_owned()]
    );

    let mut session = EmailDocumentSession::from_prepared(prepared, RenderTheme::default())
        .expect("session builds");
    assert_eq!(session.theme().max_width_px, 920);

    let mut blobs = HashMap::new();
    blobs.insert("CID:<LOGO@EXAMPLE.COM>".to_owned(), PNG_HEADER.to_vec());
    blobs.insert(
        "evil-svg".to_owned(),
        b"<svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec(),
    );
    session.set_cid_blobs(blobs);

    assert_eq!(session.cid_image("logo@example.com"), Some(PNG_HEADER));
    assert_eq!(session.cid_image("evil-svg"), None);
    assert!(
        session
            .document()
            .blocks
            .iter()
            .any(|b| matches!(b, SemanticBlock::Heading { level: 1, .. }))
    );
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Paragraph { spans }
            if spans.iter().any(|s| s.bold && s.text.contains("team"))
                && spans.iter().any(|s| s.link.as_deref() == Some("https://example.com/report") && s.text == "report")
    )));
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Image {
            cid: Some(cid),
            ..
        } if cid == "logo@example.com"
    )));
}

#[test]
fn preserves_table_cid_images_inline_kbd_and_direct_nested_lists() {
    let html = r#"
        <table>
            <caption>Summary Caption</caption>
            <tr>
                <td><img src="cid:table-logo" alt="Table Logo"><p>First</p><p>Second</p></td>
                <td><kbd>Ctrl+C</kbd> <a href="https://example.com/docs">Docs</a></td>
            </tr>
        </table>
        <blockquote><p>Quoted line</p></blockquote>
        <pre>let x = 1;</pre>
        <hr>
        <ul>
            <li>Outer</li>
            <ul><li>Nested</li></ul>
        </ul>
    "#;
    let prepared = prepare_email(html, None).expect("prepare succeeds");
    let session = EmailDocumentSession::from_prepared(prepared, RenderTheme::default())
        .expect("session builds");

    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Image {
            cid: Some(cid),
            remote_url: None,
            alt,
        } if cid == "table-logo" && alt == "Table Logo"
    )));
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Table { rows }
            if rows.iter().any(|r| r.iter().any(|c| c.iter().any(|s| s.bold && s.text == "Summary Caption")))
                && rows.iter().any(|r| r.iter().any(|c| c.iter().map(|s| s.text.as_str()).collect::<String>() == "First\nSecond"))
                && rows.iter().any(|r| r.iter().any(|c| c.iter().any(|s| s.code && s.text == "Ctrl+C")))
                && rows.iter().any(|r| r.iter().any(|c| c.iter().any(|s| s.link.as_deref() == Some("https://example.com/docs") && s.text == "Docs")))
    )));
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Blockquote { blocks: inner } if !inner.is_empty()
    )));
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::CodeBlock { text: code } if code.contains("let x = 1;")
    )));
    assert!(
        session
            .document()
            .blocks
            .iter()
            .any(|b| matches!(b, SemanticBlock::Divider))
    );
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::List { items, .. }
            if items.iter().any(|item| item.iter().any(|inner| matches!(inner, SemanticBlock::List { .. })))
    )));
}

#[test]
fn resolves_remote_image_placeholders_without_leaking_urls_in_sanitized_html() {
    let html = r#"
        <p>Intro</p>
        <img src="https://cdn.example/chart.png" alt="Chart">
        <img src="m41-remote-img:0" alt="Spoofed">
        <table><tr><td><img src="https://cdn.example/badge.webp" alt="Badge"></td></tr></table>
    "#;
    let prepared = prepare_email(html, None).expect("prepare succeeds");
    assert!(
        !prepared.sanitized_html.contains("cdn.example"),
        "sanitized_html must not contain remote hostnames: {}",
        prepared.sanitized_html
    );
    assert_eq!(
        prepared.remote_image_urls,
        vec![
            "https://cdn.example/chart.png".to_owned(),
            "https://cdn.example/badge.webp".to_owned(),
        ]
    );

    let mut session = EmailDocumentSession::from_prepared(prepared, RenderTheme::default())
        .expect("session builds");

    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Image {
            cid: None,
            remote_url: Some(url),
            alt,
        } if url == "https://cdn.example/chart.png" && alt == "Chart"
    )));
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Image {
            cid: None,
            remote_url: Some(url),
            alt,
        } if url == "https://cdn.example/badge.webp" && alt == "Badge"
    )));
    // Raw spoofed `m41-remote-img:0` must be stripped by ammonia url_schemes and not bind to URL 0.
    assert!(session.document().blocks.iter().any(|b| matches!(
        b,
        SemanticBlock::Image {
            cid: None,
            remote_url: None,
            alt,
        } if alt == "Spoofed"
    )));

    let png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 1, 2];
    let mut remote_map = HashMap::new();
    remote_map.insert("https://cdn.example/chart.png".to_owned(), png.clone());
    session.set_remote_images(remote_map);
    assert_eq!(
        session.remote_image("https://cdn.example/chart.png"),
        Some(png.as_slice())
    );
}
