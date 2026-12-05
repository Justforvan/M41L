//! Two-stage HTML preparation, raster `cid:` image validation, DoS-bounded `html5ever 0.39.0`
//! DOM parsing, and Tier 1 `SemanticDocument` / `EmailDocumentSession`.

use std::borrow::Cow;
use std::cell::{Cell, Ref, RefCell};
use std::collections::HashMap;

use html5ever::interface::{ElemName, ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::tendril::{StrTendril, TendrilSink};
use html5ever::{Attribute, LocalName, Namespace, ParseOpts, QualName, ns, parse_document};

use crate::RenderError;
use crate::plain::strip_html_to_plain;
use crate::sanitize::sanitize_native_html;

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
        let document = parse_semantic_document(&prepared.sanitized_html)?;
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

/// Parses sanitized HTML via `html5ever 0.39.0` with strict depth (`<= 128`) and node count
/// (`<= 50,000`) caps, returning a Tier 1 [`SemanticDocument`].
pub fn parse_semantic_document(sanitized_html: &str) -> Result<SemanticDocument, RenderError> {
    let sink = BoundedDomSink::new();
    let sink = parse_document(sink, ParseOpts::default()).one(sanitized_html);

    if let Some(reason) = sink.exceeded_cap.get() {
        return Err(RenderError::RenderFailed(reason));
    }

    let nodes = sink.nodes.borrow();
    // Verify post-parse tree depth as well in case html5ever reparented subtrees.
    let mut max_depth = 0usize;
    let mut stack = vec![(0usize, 0usize)];
    while let Some((id, depth)) = stack.pop() {
        if depth > MAX_DOM_DEPTH {
            return Err(RenderError::RenderFailed("dom_depth_exceeded"));
        }
        max_depth = max_depth.max(depth);
        if let Some(node) = nodes.get(id) {
            for &child in &node.children {
                stack.push((child, depth + 1));
            }
        }
    }
    let _ = max_depth;

    let mut blocks = Vec::new();
    let mut inline_buf = Vec::new();
    collect_blocks(&nodes, 0, InlineStyle::default(), &mut blocks, &mut inline_buf);
    flush_inline_paragraph(&mut blocks, &mut inline_buf);

    Ok(SemanticDocument { blocks })
}

// ---------------------------------------------------------------------------
// Bounded html5ever TreeSink (no external markup5ever_rcdom crate required)
// ---------------------------------------------------------------------------

enum DomNodeKind {
    Document,
    Element {
        name: QualName,
        attrs: Vec<(String, String)>,
    },
    Text(String),
    Other,
}

struct DomNode {
    kind: DomNodeKind,
    parent: Option<usize>,
    children: Vec<usize>,
    depth: usize,
}

struct BoundedDomSink {
    nodes: RefCell<Vec<DomNode>>,
    /// Sentinel element handle (`1`) returned once a cap is tripped so html5ever's `elem_name`
    /// never panics while draining remaining tokens.
    sentinel_elem: usize,
    node_count: Cell<usize>,
    exceeded_cap: Cell<Option<&'static str>>,
}

impl BoundedDomSink {
    fn new() -> Self {
        let doc = DomNode {
            kind: DomNodeKind::Document,
            parent: None,
            children: Vec::new(),
            depth: 0,
        };
        let sentinel = DomNode {
            kind: DomNodeKind::Element {
                name: QualName::new(None, ns!(html), LocalName::from("div")),
                attrs: Vec::new(),
            },
            parent: None,
            children: Vec::new(),
            depth: 0,
        };
        Self {
            nodes: RefCell::new(vec![doc, sentinel]),
            sentinel_elem: 1,
            node_count: Cell::new(1),
            exceeded_cap: Cell::new(None),
        }
    }

    fn alloc_node(&self, kind: DomNodeKind) -> usize {
        if self.exceeded_cap.get().is_some() {
            return self.sentinel_elem;
        }
        let next = self.node_count.get() + 1;
        if next > MAX_DOM_NODES {
            self.exceeded_cap.set(Some("dom_node_count_exceeded"));
            return self.sentinel_elem;
        }
        self.node_count.set(next);
        let mut nodes = self.nodes.borrow_mut();
        let id = nodes.len();
        nodes.push(DomNode {
            kind,
            parent: None,
            children: Vec::new(),
            depth: 0,
        });
        id
    }

    fn detach_from_parent(&self, target: usize) {
        if target == 0 || target == self.sentinel_elem {
            return;
        }
        let mut nodes = self.nodes.borrow_mut();
        if let Some(old_parent) = nodes[target].parent.take()
            && let Some(pos) = nodes[old_parent].children.iter().position(|&c| c == target)
        {
            nodes[old_parent].children.remove(pos);
        }
    }

    fn attach_child(&self, parent: usize, child_id: usize, insert_before: Option<usize>) {
        if self.exceeded_cap.get().is_some()
            || parent == self.sentinel_elem
            || child_id == self.sentinel_elem
            || child_id == 0
        {
            return;
        }
        let parent_depth = self.nodes.borrow()[parent].depth;
        let child_depth = parent_depth + 1;
        if child_depth > MAX_DOM_DEPTH {
            self.exceeded_cap.set(Some("dom_depth_exceeded"));
            return;
        }
        self.detach_from_parent(child_id);
        let mut nodes = self.nodes.borrow_mut();
        nodes[child_id].parent = Some(parent);
        nodes[child_id].depth = child_depth;
        if let Some(sibling) = insert_before
            && let Some(pos) = nodes[parent].children.iter().position(|&c| c == sibling)
        {
            nodes[parent].children.insert(pos, child_id);
            return;
        }
        nodes[parent].children.push(child_id);
    }
}

#[derive(Debug)]
struct ArenaElemName<'a>(Ref<'a, QualName>);

impl ElemName for ArenaElemName<'_> {
    fn ns(&self) -> &Namespace {
        &self.0.ns
    }

    fn local_name(&self) -> &LocalName {
        &self.0.local
    }
}

impl TreeSink for BoundedDomSink {
    type Handle = usize;
    type Output = Self;
    type ElemName<'a>
        = ArenaElemName<'a>
    where
        Self: 'a;

    fn finish(self) -> Self::Output {
        self
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {}

    fn get_document(&self) -> Self::Handle {
        0
    }

    fn elem_name<'a>(&'a self, target: &'a Self::Handle) -> Self::ElemName<'a> {
        let idx = *target;
        let sentinel = self.sentinel_elem;
        let name_ref = Ref::map(self.nodes.borrow(), |nodes| {
            let candidate = nodes.get(idx).unwrap_or(&nodes[sentinel]);
            match &candidate.kind {
                DomNodeKind::Element { name, .. } => name,
                _ => match &nodes[sentinel].kind {
                    DomNodeKind::Element { name, .. } => name,
                    _ => unreachable!("sentinel is always an Element"),
                },
            }
        });
        ArenaElemName(name_ref)
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> Self::Handle {
        let mapped_attrs = attrs
            .into_iter()
            .map(|a| (a.name.local.to_string(), a.value.to_string()))
            .collect();
        self.alloc_node(DomNodeKind::Element {
            name,
            attrs: mapped_attrs,
        })
    }

    fn create_comment(&self, _text: StrTendril) -> Self::Handle {
        self.alloc_node(DomNodeKind::Other)
    }

    fn create_pi(&self, _target: StrTendril, _data: StrTendril) -> Self::Handle {
        self.alloc_node(DomNodeKind::Other)
    }

    fn append(&self, parent: &Self::Handle, child: NodeOrText<Self::Handle>) {
        if self.exceeded_cap.get().is_some() || *parent == self.sentinel_elem {
            return;
        }
        match child {
            NodeOrText::AppendNode(id) => self.attach_child(*parent, id, None),
            NodeOrText::AppendText(text) => {
                // Merge adjacent text nodes when possible to avoid inflating node count.
                {
                    let mut nodes = self.nodes.borrow_mut();
                    if let Some(&last_id) = nodes[*parent].children.last()
                        && let DomNodeKind::Text(ref mut existing) = nodes[last_id].kind
                    {
                        existing.push_str(&text);
                        return;
                    }
                }
                let id = self.alloc_node(DomNodeKind::Text(text.to_string()));
                self.attach_child(*parent, id, None);
            }
        }
    }

    fn append_based_on_parent_node(
        &self,
        element: &Self::Handle,
        prev_element: &Self::Handle,
        child: NodeOrText<Self::Handle>,
    ) {
        let has_parent = self.nodes.borrow()[*element].parent.is_some();
        if has_parent {
            self.append_before_sibling(element, child);
        } else {
            self.append(prev_element, child);
        }
    }

    fn append_doctype_to_document(
        &self,
        _name: StrTendril,
        _public_id: StrTendril,
        _system_id: StrTendril,
    ) {
    }

    fn get_template_contents(&self, target: &Self::Handle) -> Self::Handle {
        *target
    }

    fn same_node(&self, x: &Self::Handle, y: &Self::Handle) -> bool {
        x == y
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Self::Handle, new_node: NodeOrText<Self::Handle>) {
        if self.exceeded_cap.get().is_some() {
            return;
        }
        let parent = match self.nodes.borrow()[*sibling].parent {
            Some(p) => p,
            None => return,
        };
        match new_node {
            NodeOrText::AppendNode(id) => self.attach_child(parent, id, Some(*sibling)),
            NodeOrText::AppendText(text) => {
                let id = self.alloc_node(DomNodeKind::Text(text.to_string()));
                self.attach_child(parent, id, Some(*sibling));
            }
        }
    }

    fn add_attrs_if_missing(&self, target: &Self::Handle, attrs: Vec<Attribute>) {
        if self.exceeded_cap.get().is_some() || *target == self.sentinel_elem {
            return;
        }
        let mut nodes = self.nodes.borrow_mut();
        if let DomNodeKind::Element {
            attrs: ref mut existing,
            ..
        } = nodes[*target].kind
        {
            for attr in attrs {
                let key = attr.name.local.to_string();
                if !existing.iter().any(|(k, _)| k == &key) {
                    existing.push((key, attr.value.to_string()));
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Self::Handle) {
        self.detach_from_parent(*target);
    }

    fn reparent_children(&self, node: &Self::Handle, new_parent: &Self::Handle) {
        if self.exceeded_cap.get().is_some() {
            return;
        }
        let children: Vec<usize> = {
            let mut nodes = self.nodes.borrow_mut();
            std::mem::take(&mut nodes[*node].children)
        };
        for child in children {
            self.attach_child(*new_parent, child, None);
        }
    }
}

// ---------------------------------------------------------------------------
// DOM -> Tier 1 SemanticDocument conversion
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default)]
struct InlineStyle {
    bold: bool,
    italic: bool,
    code: bool,
    underline: bool,
    strikethrough: bool,
    link: Option<String>,
}

fn collect_blocks(
    nodes: &[DomNode],
    node_id: usize,
    style: InlineStyle,
    blocks: &mut Vec<SemanticBlock>,
    inline_buf: &mut Vec<InlineSpan>,
) {
    let node = &nodes[node_id];
    match &node.kind {
        DomNodeKind::Document => {
            for &child in &node.children {
                collect_blocks(nodes, child, style.clone(), blocks, inline_buf);
            }
        }
        DomNodeKind::Text(raw) => {
            push_inline_text(inline_buf, raw, &style);
        }
        DomNodeKind::Other => {}
        DomNodeKind::Element { name, attrs } => {
            let tag = name.local.as_ref();
            match tag {
                "head" | "title" | "script" | "style" => {}
                "html" | "body" | "div" | "section" | "article" | "main" | "header" | "footer"
                | "nav" | "aside" | "center" | "figure" | "figcaption" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    for &child in &node.children {
                        collect_blocks(nodes, child, style.clone(), blocks, inline_buf);
                    }
                    flush_inline_paragraph(blocks, inline_buf);
                }
                "p" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    let mut p_spans = Vec::new();
                    for &child in &node.children {
                        collect_blocks(nodes, child, style.clone(), blocks, &mut p_spans);
                    }
                    flush_inline_paragraph(blocks, &mut p_spans);
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    let level = tag.as_bytes()[1].saturating_sub(b'0').clamp(1, 6);
                    let mut h_spans = Vec::new();
                    let mut h_images = Vec::new();
                    collect_inline_only(nodes, node_id, style, &mut h_spans, &mut h_images);
                    trim_spans(&mut h_spans);
                    if !h_spans.is_empty() {
                        blocks.push(SemanticBlock::Heading {
                            level,
                            spans: h_spans,
                        });
                    }
                    blocks.extend(h_images);
                }
                "blockquote" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    let mut inner_blocks = Vec::new();
                    let mut inner_inline = Vec::new();
                    for &child in &node.children {
                        collect_blocks(
                            nodes,
                            child,
                            style.clone(),
                            &mut inner_blocks,
                            &mut inner_inline,
                        );
                    }
                    flush_inline_paragraph(&mut inner_blocks, &mut inner_inline);
                    if !inner_blocks.is_empty() {
                        blocks.push(SemanticBlock::Blockquote {
                            blocks: inner_blocks,
                        });
                    }
                }
                "ul" | "ol" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    let ordered = tag == "ol";
                    let mut items: Vec<Vec<SemanticBlock>> = Vec::new();
                    for &child in &node.children {
                        if is_tag(nodes, child, "li") {
                            let mut item_blocks = Vec::new();
                            let mut item_inline = Vec::new();
                            for &li_child in &nodes[child].children {
                                collect_blocks(
                                    nodes,
                                    li_child,
                                    style.clone(),
                                    &mut item_blocks,
                                    &mut item_inline,
                                );
                            }
                            flush_inline_paragraph(&mut item_blocks, &mut item_inline);
                            if !item_blocks.is_empty() {
                                items.push(item_blocks);
                            }
                        } else {
                            let mut extra_blocks = Vec::new();
                            let mut extra_inline = Vec::new();
                            collect_blocks(
                                nodes,
                                child,
                                style.clone(),
                                &mut extra_blocks,
                                &mut extra_inline,
                            );
                            flush_inline_paragraph(&mut extra_blocks, &mut extra_inline);
                            if !extra_blocks.is_empty() {
                                if let Some(last_item) = items.last_mut()
                                    && (is_tag(nodes, child, "ul") || is_tag(nodes, child, "ol"))
                                {
                                    last_item.extend(extra_blocks);
                                } else {
                                    items.push(extra_blocks);
                                }
                            }
                        }
                    }
                    if !items.is_empty() {
                        blocks.push(SemanticBlock::List { ordered, items });
                    }
                }
                "pre" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    let mut text = String::new();
                    collect_raw_text(nodes, node_id, &mut text);
                    let trimmed = text.trim_matches('\n').to_owned();
                    if !trimmed.is_empty() {
                        blocks.push(SemanticBlock::CodeBlock { text: trimmed });
                    }
                }
                "table" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    let mut rows = Vec::new();
                    let mut table_images = Vec::new();
                    collect_table_rows(nodes, node_id, &style, &mut rows, &mut table_images);
                    if !rows.is_empty() {
                        blocks.push(SemanticBlock::Table { rows });
                    }
                    blocks.extend(table_images);
                }
                "hr" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    blocks.push(SemanticBlock::Divider);
                }
                "br" => {
                    push_line_break(inline_buf, &style);
                }
                "img" => {
                    flush_inline_paragraph(blocks, inline_buf);
                    let cid = attr_value(attrs, "src").and_then(|s| {
                        if s.as_bytes()
                            .get(..4)
                            .is_some_and(|p| p.eq_ignore_ascii_case(b"cid:"))
                        {
                            normalize_cid(s)
                        } else {
                            None
                        }
                    });
                    let alt = attr_value(attrs, "alt").unwrap_or("").trim().to_owned();
                    if cid.is_some() || !alt.is_empty() {
                        blocks.push(SemanticBlock::Image { cid, alt });
                    }
                }
                "a" => {
                    let mut next = style;
                    if let Some(href) = attr_value(attrs, "href") {
                        next.link = Some(href.to_owned());
                    }
                    for &child in &node.children {
                        collect_blocks(nodes, child, next.clone(), blocks, inline_buf);
                    }
                }
                "strong" | "b" => {
                    let mut next = style;
                    next.bold = true;
                    for &child in &node.children {
                        collect_blocks(nodes, child, next.clone(), blocks, inline_buf);
                    }
                }
                "em" | "i" => {
                    let mut next = style;
                    next.italic = true;
                    for &child in &node.children {
                        collect_blocks(nodes, child, next.clone(), blocks, inline_buf);
                    }
                }
                "code" | "kbd" | "samp" | "tt" => {
                    let mut next = style;
                    next.code = true;
                    for &child in &node.children {
                        collect_blocks(nodes, child, next.clone(), blocks, inline_buf);
                    }
                }
                "u" | "ins" => {
                    let mut next = style;
                    next.underline = true;
                    for &child in &node.children {
                        collect_blocks(nodes, child, next.clone(), blocks, inline_buf);
                    }
                }
                "s" | "del" | "strike" => {
                    let mut next = style;
                    next.strikethrough = true;
                    for &child in &node.children {
                        collect_blocks(nodes, child, next.clone(), blocks, inline_buf);
                    }
                }
                _ => {
                    for &child in &node.children {
                        collect_blocks(nodes, child, style.clone(), blocks, inline_buf);
                    }
                }
            }
        }
    }
}

fn collect_inline_only(
    nodes: &[DomNode],
    node_id: usize,
    style: InlineStyle,
    spans: &mut Vec<InlineSpan>,
    inline_images: &mut Vec<SemanticBlock>,
) {
    let node = &nodes[node_id];
    for &child in &node.children {
        match &nodes[child].kind {
            DomNodeKind::Text(raw) => push_inline_text(spans, raw, &style),
            DomNodeKind::Element { name, attrs } => {
                let mut next = style.clone();
                match name.local.as_ref() {
                    "br" => {
                        push_line_break(spans, &next);
                        continue;
                    }
                    "img" => {
                        let cid = attr_value(attrs, "src").and_then(|s| {
                            if s.as_bytes()
                                .get(..4)
                                .is_some_and(|p| p.eq_ignore_ascii_case(b"cid:"))
                            {
                                normalize_cid(s)
                            } else {
                                None
                            }
                        });
                        let alt = attr_value(attrs, "alt").unwrap_or("").trim().to_owned();
                        if cid.is_some() {
                            inline_images.push(SemanticBlock::Image { cid, alt });
                        } else if !alt.is_empty() {
                            push_inline_text(spans, &alt, &next);
                        }
                        continue;
                    }
                    "p" | "div" | "li" | "tr" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
                    | "blockquote" | "pre" => {
                        if !spans.is_empty()
                            && !spans.last().is_some_and(|s| s.text.ends_with('\n'))
                        {
                            push_line_break(spans, &next);
                        }
                    }
                    "td" | "th" => {
                        if !spans.is_empty()
                            && !spans
                                .last()
                                .is_some_and(|s| s.text.ends_with(|c: char| c.is_whitespace()))
                        {
                            push_inline_text(spans, " ", &next);
                        }
                    }
                    "strong" | "b" => next.bold = true,
                    "em" | "i" => next.italic = true,
                    "code" | "kbd" | "samp" | "tt" => next.code = true,
                    "u" | "ins" => next.underline = true,
                    "s" | "del" | "strike" => next.strikethrough = true,
                    "a" => {
                        if let Some(href) = attr_value(attrs, "href") {
                            next.link = Some(href.to_owned());
                        }
                    }
                    _ => {}
                }
                collect_inline_only(nodes, child, next, spans, inline_images);
            }
            _ => {}
        }
    }
}

fn collect_table_rows(
    nodes: &[DomNode],
    node_id: usize,
    style: &InlineStyle,
    rows: &mut Vec<Vec<Vec<InlineSpan>>>,
    table_images: &mut Vec<SemanticBlock>,
) {
    for &child in &nodes[node_id].children {
        if let DomNodeKind::Element { name, .. } = &nodes[child].kind {
            match name.local.as_ref() {
                "caption" => {
                    let mut caption_style = style.clone();
                    caption_style.bold = true;
                    let mut caption_spans = Vec::new();
                    collect_inline_only(nodes, child, caption_style, &mut caption_spans, table_images);
                    trim_spans(&mut caption_spans);
                    if !caption_spans.is_empty() {
                        rows.push(vec![caption_spans]);
                    }
                }
                "tr" => {
                    let mut cells = Vec::new();
                    for &cell_id in &nodes[child].children {
                        if is_tag(nodes, cell_id, "td") || is_tag(nodes, cell_id, "th") {
                            let mut cell_style = style.clone();
                            if is_tag(nodes, cell_id, "th") {
                                cell_style.bold = true;
                            }
                            let mut cell_spans = Vec::new();
                            collect_inline_only(
                                nodes,
                                cell_id,
                                cell_style,
                                &mut cell_spans,
                                table_images,
                            );
                            trim_spans(&mut cell_spans);
                            cells.push(cell_spans);
                        }
                    }
                    if !cells.is_empty() {
                        rows.push(cells);
                    }
                }
                "thead" | "tbody" | "tfoot" => {
                    collect_table_rows(nodes, child, style, rows, table_images);
                }
                _ => {}
            }
        }
    }
}

fn collect_raw_text(nodes: &[DomNode], node_id: usize, out: &mut String) {
    match &nodes[node_id].kind {
        DomNodeKind::Text(t) => out.push_str(t),
        DomNodeKind::Element { name, .. } if name.local.as_ref() == "br" => out.push('\n'),
        _ => {
            for &child in &nodes[node_id].children {
                collect_raw_text(nodes, child, out);
            }
        }
    }
}

fn is_tag(nodes: &[DomNode], id: usize, expected: &str) -> bool {
    matches!(
        &nodes[id].kind,
        DomNodeKind::Element { name, .. } if name.local.as_ref() == expected
    )
}

fn attr_value<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.as_str())
}

fn push_inline_text(spans: &mut Vec<InlineSpan>, raw: &str, style: &InlineStyle) {
    let collapsed = collapse_html_whitespace(raw);
    if collapsed.is_empty() {
        return;
    }
    if collapsed == " "
        && (spans.is_empty()
            || spans
                .last()
                .is_some_and(|s| s.text.ends_with(' ') || s.text.ends_with('\n')))
    {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.bold == style.bold
        && last.italic == style.italic
        && last.code == style.code
        && last.underline == style.underline
        && last.strikethrough == style.strikethrough
        && last.link == style.link
    {
        last.text.push_str(&collapsed);
        return;
    }
    spans.push(InlineSpan {
        text: collapsed,
        bold: style.bold,
        italic: style.italic,
        code: style.code,
        underline: style.underline,
        strikethrough: style.strikethrough,
        link: style.link.clone(),
    });
}

fn push_line_break(spans: &mut Vec<InlineSpan>, style: &InlineStyle) {
    if let Some(last) = spans.last_mut() {
        if !last.text.ends_with('\n') {
            last.text.push('\n');
        }
    } else {
        spans.push(InlineSpan {
            text: "\n".to_owned(),
            bold: style.bold,
            italic: style.italic,
            code: style.code,
            underline: style.underline,
            strikethrough: style.strikethrough,
            link: style.link.clone(),
        });
    }
}

fn collapse_html_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_ws = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
    out
}

fn trim_spans(spans: &mut Vec<InlineSpan>) {
    while let Some(first) = spans.first_mut() {
        let trimmed = first.text.trim_start_matches(' ');
        if trimmed.is_empty() {
            spans.remove(0);
        } else {
            if trimmed.len() != first.text.len() {
                first.text = trimmed.to_owned();
            }
            break;
        }
    }
    while let Some(last) = spans.last_mut() {
        let trimmed = last.text.trim_end_matches(' ');
        if trimmed.is_empty() {
            spans.pop();
        } else {
            if trimmed.len() != last.text.len() {
                last.text = trimmed.to_owned();
            }
            break;
        }
    }
}

fn flush_inline_paragraph(blocks: &mut Vec<SemanticBlock>, inline_buf: &mut Vec<InlineSpan>) {
    if inline_buf.is_empty() {
        return;
    }
    let mut spans = std::mem::take(inline_buf);
    trim_spans(&mut spans);
    if !spans.is_empty() {
        blocks.push(SemanticBlock::Paragraph { spans });
    }
}

#[cfg(test)]
mod tests {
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
        assert!(!is_safe_raster_image(b"<svg xmlns='http://www.w3.org/2000/svg'></svg>"));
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
        assert!(session.document().blocks.iter().any(|b| matches!(
            b,
            SemanticBlock::Divider
        )));
        assert!(session.document().blocks.iter().any(|b| matches!(
            b,
            SemanticBlock::List { items, .. }
                if items.iter().any(|item| item.iter().any(|inner| matches!(inner, SemanticBlock::List { .. })))
        )));
    }
}
