//! Panic-safe blocking HTML preparation and Tier 1 `SemanticDocument` flat paper-frame renderer.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};

use iced::font::{Family, Style as FontStyle, Weight};
use iced::widget::{button, column, container, image, row, text};
use iced::{Alignment, Background, Border, Color, Element, Fill, Font, Length, Padding};
use mail_core::domain::MessageId;
use mail_render::document::{
    EmailDocumentSession, InlineSpan, RenderTheme, SemanticBlock, prepare_email,
};

use crate::app::Message;
use crate::app::widgets::hairline_rule;
use crate::theme::{icons, tokens};

/// Ready-to-render Tier 1 HTML session with pre-built Iced raster image handles for local `cid:`
/// and opt-in remote images so `view()` never clones image bytes per frame.
#[derive(Debug, Clone)]
pub struct PreparedHtmlSession {
    pub session: EmailDocumentSession,
    pub cid_handles: HashMap<String, image::Handle>,
    pub remote_handles: HashMap<String, image::Handle>,
}

impl PreparedHtmlSession {
    pub fn new(session: EmailDocumentSession) -> Self {
        let mut cid_handles = HashMap::new();
        for cid in session.cid_ids() {
            if let Some(bytes) = session.cid_image(cid) {
                cid_handles.insert(cid.clone(), image::Handle::from_bytes(bytes.to_vec()));
            }
        }
        Self {
            session,
            cid_handles,
            remote_handles: HashMap::new(),
        }
    }

    /// Injects validated opt-in remote image blobs keyed by exact pre-redirect URL and rebuilds
    /// Iced image handles for smooth repainting.
    pub fn set_remote_images(&mut self, blobs: HashMap<String, Vec<u8>>) {
        self.session.set_remote_images(blobs);
        self.remote_handles.clear();
        for url in self.session.remote_image_urls() {
            if let Some(bytes) = self.session.remote_image(url) {
                self.remote_handles
                    .insert(url.clone(), image::Handle::from_bytes(bytes.to_vec()));
            }
        }
    }
}

/// Per-message HTML preparation state inside `MessageViewState`.
#[derive(Debug, Clone)]
pub enum MessageHtmlState {
    Preparing,
    Ready(Box<PreparedHtmlSession>),
    DegradedPlain(String),
}

/// Runs `mail_render::document::prepare_email` + `EmailDocumentSession::from_prepared` inside
/// `std::panic::catch_unwind` (intended to execute on `tokio::task::spawn_blocking`).
///
/// Logs strictly redacted warnings on error or panic (zero HTML, URLs, emails, or subjects).
pub(crate) fn prepare_html_session_blocking(
    raw_html: String,
    raw_plain: Option<String>,
    cid_blobs: HashMap<String, Vec<u8>>,
) -> Result<EmailDocumentSession, &'static str> {
    run_with_panic_containment(|| {
        let prepared = prepare_email(&raw_html, raw_plain.as_deref()).map_err(|err| {
            tracing::warn!(
                target: "mail_ui::html_render",
                error = %err,
                "html_prepare_degraded_to_plain"
            );
            "html_prepare_failed"
        })?;
        let mut session =
            EmailDocumentSession::from_prepared(prepared, RenderTheme::default()).map_err(
                |err| {
                    tracing::warn!(
                        target: "mail_ui::html_render",
                        error = %err,
                        "html_session_degraded_to_plain"
                    );
                    "html_session_failed"
                },
            )?;
        session.set_cid_blobs(cid_blobs);
        Ok(session)
    })
}

/// Executes a fallible HTML rendering closure inside `std::panic::catch_unwind`, converting any
/// panic into a redacted error so the caller degrades cleanly to zero-network `plain_fallback`.
pub(crate) fn run_with_panic_containment<T, F>(f: F) -> Result<T, &'static str>
where
    F: FnOnce() -> Result<T, &'static str>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(res) => res,
        Err(_) => {
            tracing::warn!(
                target: "mail_ui::html_render",
                "html_render_panicked_degraded_to_plain"
            );
            Err("html_render_panicked")
        }
    }
}

/// Renders a selectable plain-text body using `iced_selection 0.5.0` (supports drag-select and
/// `Ctrl+C` copy).
pub(crate) fn view_selectable_plain_body<'a>(plain: &'a str) -> Element<'a, Message> {
    container(
        iced_selection::text(plain)
            .size(tokens::BODY_LG.size)
            .line_height(tokens::BODY_LG.line_height)
            .font(tokens::BODY_LG.font)
            .width(Fill)
            .style(selectable_text_style(tokens::INK_PRIMARY)),
    )
    .max_width(tokens::CANVAS_PROSE_MAX_WIDTH)
    .width(Fill)
    .into()
}

/// Compact hairline `[image-off] Load images` button rendered above an HTML message only when
/// blocked remote images exist and have not been opted into for this viewing session.
pub(crate) fn view_load_remote_images_button<'a>(
    message_id: MessageId,
    loading: bool,
    enabled: bool,
    focused: bool,
    window_width: f32,
) -> Element<'a, Message> {
    let label = if loading {
        "Loading images"
    } else {
        "Load images"
    };
    let content = row![
        icons::icon(
            icons::IconKind::ImageOff,
            icons::ICON_SIZE_SM,
            tokens::INK_SECONDARY,
        ),
        text(label)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::LABEL_MD.font)
            .color(tokens::INK_SECONDARY),
    ]
    .spacing(tokens::SPACE_2)
    .align_y(Alignment::Center);

    button(content)
        .height(tokens::tap_height(window_width))
        .padding(Padding {
            top: tokens::SPACE_1,
            bottom: tokens::SPACE_1,
            left: tokens::SPACE_3,
            right: tokens::SPACE_3,
        })
        .style(move |_theme, status| {
            let bg = match status {
                button::Status::Hovered | button::Status::Pressed => tokens::SURFACE_WELL,
                button::Status::Active | button::Status::Disabled => tokens::CANVAS,
            };
            button::Style {
                background: Some(Background::Color(bg)),
                text_color: tokens::INK_SECONDARY,
                border: Border {
                    color: if focused {
                        tokens::PRIMARY
                    } else {
                        tokens::BORDER_HAIRLINE
                    },
                    width: if focused {
                        tokens::FOCUS_RING_WIDTH
                    } else {
                        tokens::HAIRLINE_WIDTH
                    },
                    radius: tokens::RADIUS_SM.into(),
                },
                ..button::Style::default()
            }
        })
        .on_press_maybe((enabled && !loading).then_some(Message::LoadRemoteImages(message_id)))
        .into()
}

/// Renders a Tier 1 [`SemanticDocument`] inside the flat `920px` `SURFACE_PURE` paper frame
/// (`1px BORDER_HAIRLINE`, `RADIUS_MD`, zero drop shadow, zero nested scrollable).
pub(crate) fn view_html_paper_frame<'a>(
    prepared: &'a PreparedHtmlSession,
    window_width: f32,
) -> Element<'a, Message> {
    let max_image_width = tokens::html_image_max_width(window_width);
    let blocks = &prepared.session.document().blocks;
    let body: Element<'a, Message> = if blocks.is_empty() {
        iced_selection::text(prepared.session.plain_fallback())
            .size(tokens::BODY_LG.size)
            .line_height(tokens::BODY_LG.line_height)
            .font(tokens::BODY_LG.font)
            .width(Fill)
            .style(selectable_text_style(tokens::INK_PRIMARY))
            .into()
    } else {
        view_blocks(blocks, prepared, 0, max_image_width)
    };

    container(body)
        .width(Fill)
        .max_width(tokens::HTML_PAPER_MAX_WIDTH)
        .padding(tokens::SPACE_6)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_PURE)),
            border: Border {
                color: tokens::BORDER_HAIRLINE,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_MD.into(),
            },
            ..container::Style::default()
        })
        .into()
}

fn view_blocks<'a>(
    blocks: &'a [SemanticBlock],
    prepared: &'a PreparedHtmlSession,
    depth: usize,
    max_image_width: f32,
) -> Element<'a, Message> {
    let mut col = column![].spacing(tokens::SPACE_3).width(Fill);
    for block in blocks {
        if let Some(el) = view_block(block, prepared, depth, max_image_width) {
            col = col.push(el);
        }
    }
    col.into()
}

fn view_block<'a>(
    block: &'a SemanticBlock,
    prepared: &'a PreparedHtmlSession,
    depth: usize,
    max_image_width: f32,
) -> Option<Element<'a, Message>> {
    // Guard against pathological recursion even after parser caps.
    if depth > 64 {
        return None;
    }

    match block {
        SemanticBlock::Heading { level, spans } => {
            let scale = match level {
                1 => tokens::HEADLINE_MD,
                2 => tokens::HEADLINE_SM,
                _ => tokens::BODY_LG,
            };
            let rich = build_rich_text(spans, scale.size, scale.line_height, true);
            Some(rich)
        }
        SemanticBlock::Paragraph { spans } => Some(build_rich_text(
            spans,
            tokens::BODY_LG.size,
            tokens::BODY_LG.line_height,
            false,
        )),
        SemanticBlock::Blockquote { blocks } => {
            let inner = view_blocks(blocks, prepared, depth + 1, max_image_width);
            let bar = container(iced::widget::space())
                .width(3.0)
                .height(Fill)
                .style(|_theme| container::Style {
                    background: Some(Background::Color(tokens::BORDER_HAIRLINE)),
                    ..container::Style::default()
                });
            let quoted = row![
                bar,
                container(inner)
                    .width(Fill)
                    .padding(Padding {
                        top: tokens::SPACE_1,
                        bottom: tokens::SPACE_1,
                        left: tokens::SPACE_3,
                        right: 0.0,
                    }),
            ]
            .width(Fill);
            Some(quoted.into())
        }
        SemanticBlock::List { ordered, items } => {
            let mut list_col = column![].spacing(tokens::SPACE_2).width(Fill);
            for (idx, item_blocks) in items.iter().enumerate() {
                let marker = if *ordered {
                    format!("{}.", idx + 1)
                } else {
                    "•".to_owned()
                };
                let marker_el = text(marker)
                    .size(tokens::BODY_LG.size)
                    .line_height(tokens::BODY_LG.line_height)
                    .font(tokens::BODY_LG.font)
                    .color(tokens::INK_SECONDARY);
                let item_row = row![
                    marker_el,
                    view_blocks(item_blocks, prepared, depth + 1, max_image_width)
                ]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Start)
                    .width(Fill);
                list_col = list_col.push(item_row);
            }
            Some(
                container(list_col)
                    .padding(Padding {
                        top: 0.0,
                        bottom: 0.0,
                        left: tokens::SPACE_3,
                        right: 0.0,
                    })
                    .width(Fill)
                    .into(),
            )
        }
        SemanticBlock::CodeBlock { text: code } => Some(
            container(
                iced_selection::text(code.as_str())
                    .size(tokens::MONO_SM.size)
                    .line_height(tokens::MONO_SM.line_height)
                    .font(tokens::FONT_MONO)
                    .width(Fill)
                    .style(selectable_text_style(tokens::INK_PRIMARY)),
            )
            .width(Fill)
            .padding(tokens::SPACE_3)
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::SURFACE_WELL)),
                border: Border {
                    color: tokens::BORDER_HAIRLINE,
                    width: tokens::HAIRLINE_WIDTH,
                    radius: tokens::RADIUS_XS.into(),
                },
                ..container::Style::default()
            })
            .into(),
        ),
        SemanticBlock::Table { rows: table_rows } => {
            let mut table_col = column![].spacing(tokens::SPACE_2).width(Fill);
            for (r_idx, cells) in table_rows.iter().enumerate() {
                if r_idx > 0 {
                    table_col = table_col.push(hairline_rule());
                }
                let mut r = row![].spacing(tokens::SPACE_3).width(Fill);
                for cell_spans in cells {
                    let cell_el = if cell_spans.is_empty() {
                        text("").width(Fill).into()
                    } else {
                        build_rich_text(
                            cell_spans,
                            tokens::BODY_MD.size,
                            tokens::BODY_MD.line_height,
                            false,
                        )
                    };
                    r = r.push(container(cell_el).width(Fill));
                }
                table_col = table_col.push(r);
            }
            Some(table_col.into())
        }
        SemanticBlock::Image {
            cid,
            remote_url,
            alt,
        } => {
            if let Some(cid_key) = cid.as_deref()
                && let Some(handle) = prepared.cid_handles.get(cid_key)
            {
                let img = image(handle.clone()).width(Length::Shrink);
                return Some(
                    container(img)
                        .max_width(max_image_width)
                        .clip(true)
                        .into(),
                );
            }
            if let Some(url) = remote_url.as_deref()
                && let Some(handle) = prepared.remote_handles.get(url)
            {
                let img = image(handle.clone()).width(Length::Shrink);
                return Some(
                    container(img)
                        .max_width(max_image_width)
                        .clip(true)
                        .into(),
                );
            }
            if !alt.is_empty() {
                return Some(
                    iced_selection::text(alt.as_str())
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .style(selectable_text_style(tokens::INK_MUTED))
                        .into(),
                );
            }
            None
        }
        SemanticBlock::Divider => Some(hairline_rule()),
    }
}

fn build_rich_text<'a>(
    spans: &'a [InlineSpan],
    size: f32,
    line_height: iced::Pixels,
    force_bold: bool,
) -> Element<'a, Message> {
    let iced_spans: Vec<iced_selection::text::Span<'a, String, Font>> = spans
        .iter()
        .map(|s| {
            let mut sp = iced_selection::span(s.text.as_str());
            let font = font_for_span(s, force_bold);
            sp = sp.font(font);
            if let Some(href) = &s.link {
                sp = sp
                    .color(tokens::PRIMARY_STRONG)
                    .underline(true)
                    .link(href.clone());
            } else {
                sp = sp.color(tokens::INK_PRIMARY);
                if s.underline {
                    sp = sp.underline(true);
                }
            }
            if s.strikethrough {
                sp = sp.strikethrough(true);
            }
            sp
        })
        .collect();

    iced_selection::rich_text(iced_spans)
        .size(size)
        .line_height(line_height)
        .width(Fill)
        .style(selectable_text_style(tokens::INK_PRIMARY))
        .on_link_click(Message::OpenHyperlink)
        .into()
}

fn font_for_span(span: &InlineSpan, force_bold: bool) -> Font {
    if span.code {
        return tokens::FONT_MONO;
    }
    let weight = if force_bold || span.bold {
        Weight::Semibold
    } else {
        Weight::Normal
    };
    let style = if span.italic {
        FontStyle::Italic
    } else {
        FontStyle::Normal
    };
    Font {
        family: Family::Name(tokens::FONT_FAMILY_SANS),
        weight,
        style,
        ..Font::DEFAULT
    }
}

fn selectable_text_style(color: Color) -> impl Fn(&iced::Theme) -> iced_selection::text::Style {
    move |_theme| iced_selection::text::Style {
        color: Some(color),
        selection: tokens::PRIMARY_SOFT,
    }
}
