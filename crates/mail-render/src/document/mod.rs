//! Two-stage HTML preparation, raster `cid:` image validation, DoS-bounded `html5ever 0.39.0`
//! DOM parsing, and Tier 1 `SemanticDocument` / `EmailDocumentSession`.

mod dom;
#[cfg(test)]
mod tests;

use std::collections::HashMap;

use crate::RenderError;
use crate::plain::strip_html_to_plain;
use crate::sanitize::sanitize_native_html;

pub use self::dom::{parse_semantic_document, parse_semantic_document_with_remote_urls};
pub use crate::sanitize::normalize_cid;

/// Maximum permitted DOM nesting depth after sanitization.
pub const MAX_DOM_DEPTH: usize = 128;

/// Maximum permitted DOM node count after sanitization.
pub const MAX_DOM_NODES: usize = 50_000;

/// Default maximum width for the flat HTML paper frame (`920px`).
pub const DEFAULT_RENDER_MAX_WIDTH_PX: u32 = 920;

/// Rendering theme constraints passed to [`EmailDocumentSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderTheme {
    pub max_width_px: u32,
}

impl Default for RenderTheme {
    fn default() -> Self {
        Self {
            max_width_px: DEFAULT_RENDER_MAX_WIDTH_PX,
        }
    }
}

/// Output of stage 1 pure email preparation (`prepare_email`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedEmail {
    pub sanitized_html: String,
    pub plain_fallback: String,
    pub remote_image_urls: Vec<String>,
    pub cid_ids: Vec<String>,
}

/// Inline styled text run inside a [`SemanticBlock`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub link: Option<String>,
}

/// Tier 1 semantic block extracted from sanitized HTML.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticBlock {
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    Paragraph {
        spans: Vec<InlineSpan>,
    },
    Blockquote {
        blocks: Vec<SemanticBlock>,
    },
    List {
        ordered: bool,
        items: Vec<Vec<SemanticBlock>>,
    },
    CodeBlock {
        text: String,
    },
    Table {
        rows: Vec<Vec<Vec<InlineSpan>>>,
    },
    Image {
        cid: Option<String>,
        remote_url: Option<String>,
        alt: String,
    },
    Divider,
}

/// Tier 1 semantic representation of a sanitized HTML email.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SemanticDocument {
    pub blocks: Vec<SemanticBlock>,
}

/// Stateful per-message HTML rendering session holding the Tier 1 [`SemanticDocument`]
/// and verified local `cid:` / opt-in remote raster image bytes.
#[derive(Debug, Clone)]
pub struct EmailDocumentSession {
    theme: RenderTheme,
    prepared: PreparedEmail,
    document: SemanticDocument,
    cid_blobs: HashMap<String, Vec<u8>>,
    remote_images: HashMap<String, Vec<u8>>,
}

impl EmailDocumentSession {
    /// Parses `prepared.sanitized_html` with `html5ever 0.39.0` under the DoS caps
    /// (`depth <= 128`, `nodes <= 50,000`) and constructs a Tier 1 [`SemanticDocument`].
    pub fn from_prepared(
        prepared: PreparedEmail,
        theme: RenderTheme,
    ) -> Result<Self, RenderError> {
        let document = parse_semantic_document_with_remote_urls(
            &prepared.sanitized_html,
            &prepared.remote_image_urls,
        )?;
        Ok(Self {
            theme,
            prepared,
            document,
            cid_blobs: HashMap::new(),
            remote_images: HashMap::new(),
        })
    }

    /// Injects local `cid:` image blobs, normalizing keys and accepting only verified raster
    /// formats (`PNG`, `JPEG`, `GIF`, `WebP`, `BMP`). SVG/XML and invalid payloads are rejected.
    pub fn set_cid_blobs(&mut self, blobs: HashMap<String, Vec<u8>>) {
        self.cid_blobs.clear();
        for (raw_cid, bytes) in blobs {
            if let Some(norm) = normalize_cid(&raw_cid)
                && is_safe_raster_image(&bytes)
            {
                self.cid_blobs.insert(norm, bytes);
            }
        }
    }

    /// Injects opt-in remote image blobs keyed by exact pre-redirect URL, accepting only
    /// verified raster formats (`PNG`, `JPEG`, `GIF`, `WebP`, `BMP`).
    pub fn set_remote_images(&mut self, blobs: HashMap<String, Vec<u8>>) {
        self.remote_images.clear();
        for (url, bytes) in blobs {
            if is_safe_raster_image(&bytes) {
                self.remote_images.insert(url, bytes);
            }
        }
    }

    pub fn theme(&self) -> RenderTheme {
        self.theme
    }

    pub fn prepared(&self) -> &PreparedEmail {
        &self.prepared
    }

    pub fn document(&self) -> &SemanticDocument {
        &self.document
    }

    pub fn cid_image(&self, cid: &str) -> Option<&[u8]> {
        let norm = normalize_cid(cid)?;
        self.cid_blobs.get(&norm).map(Vec::as_slice)
    }

    pub fn remote_image(&self, url: &str) -> Option<&[u8]> {
        self.remote_images.get(url).map(Vec::as_slice)
    }

    pub fn plain_fallback(&self) -> &str {
        &self.prepared.plain_fallback
    }

    pub fn remote_image_urls(&self) -> &[String] {
        &self.prepared.remote_image_urls
    }

    pub fn cid_ids(&self) -> &[String] {
        &self.prepared.cid_ids
    }
}

/// Stage 1 pure email preparation: sanitizes raw HTML under the Native zero-JS profile and
/// produces a zero-network plain-text fallback when `raw_plain` is absent or blank.
pub fn prepare_email(
    raw_html: &str,
    raw_plain: Option<&str>,
) -> Result<PreparedEmail, RenderError> {
    let sanitized = sanitize_native_html(raw_html)?;
    let plain_fallback = if let Some(plain) = raw_plain.filter(|s| !s.trim().is_empty()) {
        plain.to_owned()
    } else {
        strip_html_to_plain(&sanitized.sanitized_html)
    };

    Ok(PreparedEmail {
        sanitized_html: sanitized.sanitized_html,
        plain_fallback,
        remote_image_urls: sanitized.remote_image_urls,
        cid_ids: sanitized.cid_ids,
    })
}

/// Validates image bytes strictly by raster magic headers (`PNG`, `JPEG`, `GIF`, `WebP`, `BMP`).
///
/// Rejects SVG (`image/svg+xml`, `<svg`, `<?xml`) and all other non-raster payloads.
pub fn is_safe_raster_image(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    // PNG: 89 50 4E 47 0D 0A 1A 0A
    if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        return true;
    }
    // JPEG: FF D8 FF
    if bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return true;
    }
    // GIF87a / GIF89a
    if bytes.len() >= 6 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return true;
    }
    // WebP: RIFF....WEBP
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return true;
    }
    // BMP: "BM" + 14-byte BITMAPFILEHEADER minimum
    if bytes.len() >= 14 && bytes.starts_with(b"BM") {
        return true;
    }
    false
}
