//! Light Calm single-canvas focused thread reading view renderer.

use iced::widget::{column, container, row, scrollable, space, text, text_editor, tooltip};
use iced::{Alignment, Background, Border, Color, Element, Fill, Padding};
use mail_core::domain::{
    LocalDraft, MessageBodyState, StandardFolder, ThreadDetail, ThreadMessageDetail,
};

use super::html_view::{
    view_html_paper_frame, view_load_remote_images_button, view_selectable_plain_body,
};
use super::{
    MessageBodyFetchStatus, MessageHtmlState, QuickReplyFocus, format_message_timestamp,
    has_received_source, header_triage_action,
};
use crate::app::composer::ComposerSaveStatus;
use crate::app::focus::{MessageViewFocus, SurfaceFocus};
use crate::app::mailbox_list::{RowTriageControl, triage_controls_for_folder};
use crate::app::widgets::{
    IconButtonStyle, account_monogram, focus_ring, hairline_rule, quiet_scrollbar_style,
    quiet_vertical_scrollbar, send_pill, tooltip_icon_button, view_info_banner_with_action,
    view_loading_status,
};
use crate::app::{AppState, Message};
use crate::theme::{icons, tokens};

impl AppState {
    pub(in crate::app) fn view_message_view(&self) -> Element<'_, Message> {
        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let button_size = tokens::icon_button_size(self.window_width);

        let header = self.view_message_view_header(button_size);

        let mut root = column![header]
            .spacing(tokens::SPACE_4)
            .width(Fill)
            .height(Fill)
            .padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_6,
                left: gutter_x,
                right: gutter_x,
            });

        if let Some(banner) = self.view_error_banner() {
            root = root.push(banner);
        }

        if let Some(notice) = self.message_view.browser_fallback_notice.as_deref() {
            root = root.push(view_info_banner_with_action(
                notice,
                icons::IconKind::Close,
                "Dismiss",
                Message::DismissBrowserFallbackNotice,
                button_size,
            ));
        }

        let body_stream: Element<'_, Message> = if let Some(detail) = &self.message_view.detail {
            self.view_thread_detail(detail, button_size)
        } else if self.message_view.loading {
            view_thread_loading_skeleton()
        } else {
            view_empty_thread()
        };

        let centered_stream = container(
            container(body_stream)
                .width(Fill)
                .max_width(tokens::HTML_PAPER_MAX_WIDTH),
        )
        .width(Fill)
        .center_x(Fill)
        .padding(Padding {
            top: 0.0,
            right: tokens::SPACE_3,
            bottom: tokens::SPACE_8,
            left: 0.0,
        });

        let scroll = scrollable(centered_stream)
            .id(self.message_view.scrollable_id.clone())
            .width(Fill)
            .height(Fill)
            .direction(quiet_vertical_scrollbar())
            .style(|_theme, status| quiet_scrollbar_style(status));

        root = root.push(scroll);
        root.into()
    }

    /// Single full-width top bar directly on `tokens::CANVAS` (`<-` Back on left; icon-only
    /// folder-appropriate triage controls on right; zero secondary toolbar row).
    fn view_message_view_header(&self, button_size: f32) -> Element<'_, Message> {
        let interactions_enabled = !self.shutting_down && self.modal.is_none();
        let back_btn = tooltip_icon_button(
            icons::IconKind::Back,
            icons::ICON_SIZE,
            button_size,
            "Back",
            IconButtonStyle::Normal {
                active: false,
                focused: self.is_surface_focus(&SurfaceFocus::MessageView(MessageViewFocus::Back)),
            },
            interactions_enabled.then_some(Message::BackFromMessageView),
            tooltip::Position::Bottom,
        );

        let controls = triage_controls_for_folder(self.message_view.folder);
        let is_unread = self
            .message_view
            .detail
            .as_ref()
            .is_some_and(|d| d.is_unread);
        let is_starred = self
            .message_view
            .detail
            .as_ref()
            .is_some_and(|d| d.is_starred);
        let can_triage = interactions_enabled && self.message_view.detail.is_some();
        let has_messages = self
            .message_view
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.messages.is_empty());
        let has_reply_source = self
            .message_view
            .detail
            .as_ref()
            .is_some_and(has_received_source);

        let mut actions = row![].spacing(tokens::SPACE_1).align_y(Alignment::Center);
        actions = actions.push(tooltip_icon_button(
            icons::IconKind::Reply,
            icons::ICON_SIZE,
            button_size,
            "Reply",
            IconButtonStyle::Normal {
                active: false,
                focused: self.is_surface_focus(&SurfaceFocus::MessageView(MessageViewFocus::Reply)),
            },
            (interactions_enabled && has_reply_source).then_some(Message::ReplyFromMessageView),
            tooltip::Position::Bottom,
        ));
        actions = actions.push(tooltip_icon_button(
            icons::IconKind::ReplyAll,
            icons::ICON_SIZE,
            button_size,
            "Reply All",
            IconButtonStyle::Normal {
                active: false,
                focused: self
                    .is_surface_focus(&SurfaceFocus::MessageView(MessageViewFocus::ReplyAll)),
            },
            (interactions_enabled && has_reply_source).then_some(Message::ReplyAllFromMessageView),
            tooltip::Position::Bottom,
        ));
        actions = actions.push(tooltip_icon_button(
            icons::IconKind::Forward,
            icons::ICON_SIZE,
            button_size,
            "Forward",
            IconButtonStyle::Normal {
                active: false,
                focused: self
                    .is_surface_focus(&SurfaceFocus::MessageView(MessageViewFocus::Forward)),
            },
            (interactions_enabled && has_messages).then_some(Message::ForwardFromMessageView),
            tooltip::Position::Bottom,
        ));
        for &ctrl in controls {
            let focused =
                self.is_surface_focus(&SurfaceFocus::MessageView(MessageViewFocus::Triage(ctrl)));
            actions = actions.push(build_header_triage_button(
                ctrl,
                self.message_view.folder,
                is_unread,
                is_starred,
                can_triage,
                focused,
                button_size,
            ));
        }

        if self.message_view.has_html_messages() {
            let plain_label = if self.message_view.plain_text_mode {
                "HTML view"
            } else {
                "Plain-Text"
            };
            actions = actions.push(tooltip_icon_button(
                icons::IconKind::PlainText,
                icons::ICON_SIZE,
                button_size,
                plain_label,
                IconButtonStyle::Normal {
                    active: self.message_view.plain_text_mode,
                    focused: self
                        .is_surface_focus(&SurfaceFocus::MessageView(MessageViewFocus::PlainText)),
                },
                interactions_enabled.then_some(Message::TogglePlainTextMode),
                tooltip::Position::Bottom,
            ));
            actions = actions.push(tooltip_icon_button(
                icons::IconKind::OpenBrowser,
                icons::ICON_SIZE,
                button_size,
                "Open Original in Browser",
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.is_surface_focus(&SurfaceFocus::MessageView(
                        MessageViewFocus::OpenBrowser,
                    )),
                },
                interactions_enabled.then_some(Message::OpenInBrowser),
                tooltip::Position::Bottom,
            ));
        }

        row![back_btn, space::horizontal(), actions]
            .align_y(Alignment::Center)
            .width(Fill)
            .into()
    }

    fn view_thread_detail<'a>(
        &'a self,
        detail: &'a ThreadDetail,
        button_size: f32,
    ) -> Element<'a, Message> {
        let subject_text = if detail.subject.trim().is_empty() {
            "(No subject)"
        } else {
            detail.subject.as_str()
        };

        let mut content = column![
            text(subject_text)
                .size(tokens::HEADLINE_LG.size)
                .line_height(tokens::HEADLINE_LG.line_height)
                .font(tokens::HEADLINE_LG.font)
                .color(tokens::INK_PRIMARY)
                .width(Fill),
        ]
        .spacing(tokens::SPACE_6)
        .width(Fill);

        if detail.messages.is_empty() {
            content = content.push(view_empty_thread());
            return content.into();
        }

        let mut messages_col = column![].spacing(tokens::SPACE_8).width(Fill);
        for (idx, msg) in detail.messages.iter().enumerate() {
            if idx > 0 {
                messages_col = messages_col.push(hairline_rule());
            }
            messages_col = messages_col.push(self.view_message_entry(msg, button_size));
        }

        content = content.push(messages_col);
        if self.message_view.quick_reply.preparing || self.message_view.quick_reply.draft.is_some()
        {
            content = content.push(self.view_quick_reply_dock(button_size));
        }
        content.into()
    }

    fn view_message_entry<'a>(
        &'a self,
        msg: &'a ThreadMessageDetail,
        button_size: f32,
    ) -> Element<'a, Message> {
        let sender_label = if msg.from_name.trim().is_empty() {
            if msg.from_address.trim().is_empty() {
                "Unknown sender"
            } else {
                msg.from_address.as_str()
            }
        } else {
            msg.from_name.as_str()
        };

        let initials = account_monogram(sender_label);
        let avatar = container(
            text(initials)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::FONT_SANS_SEMI_BOLD)
                .color(tokens::INK_SECONDARY),
        )
        .width(tokens::AVATAR_ROW_SIZE)
        .height(tokens::AVATAR_ROW_SIZE)
        .center_x(tokens::AVATAR_ROW_SIZE)
        .center_y(tokens::AVATAR_ROW_SIZE)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        });

        let mut sender_line = row![
            text(sender_label)
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::FONT_SANS_SEMI_BOLD)
                .color(tokens::INK_PRIMARY),
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center);

        if !msg.from_name.trim().is_empty() && !msg.from_address.trim().is_empty() {
            sender_line = sender_line.push(
                text(msg.from_address.as_str())
                    .size(tokens::BODY_SM.size)
                    .line_height(tokens::BODY_SM.line_height)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_MUTED),
            );
        }

        if msg.standard_folder == StandardFolder::Sent {
            let sent_tag = container(
                text("Sent")
                    .size(tokens::LABEL_SM.size)
                    .line_height(tokens::LABEL_SM.line_height)
                    .font(tokens::LABEL_SM.font)
                    .color(tokens::INK_SECONDARY),
            )
            .padding(Padding {
                top: 2.0,
                bottom: 2.0,
                left: tokens::SPACE_2,
                right: tokens::SPACE_2,
            })
            .style(|_theme| container::Style {
                background: Some(Background::Color(tokens::SURFACE_WELL)),
                border: Border {
                    color: tokens::BORDER_HAIRLINE,
                    width: tokens::HAIRLINE_WIDTH,
                    radius: tokens::RADIUS_XS.into(),
                },
                ..container::Style::default()
            });
            sender_line = sender_line.push(sent_tag);
        }

        let mut meta_col = column![sender_line].spacing(tokens::SPACE_1).width(Fill);

        if !msg.to_addresses.is_empty() {
            let to_line = format!("To: {}", msg.to_addresses.join(", "));
            meta_col = meta_col.push(
                text(to_line)
                    .size(tokens::BODY_SM.size)
                    .line_height(tokens::BODY_SM.line_height)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_MUTED),
            );
        }
        if !msg.cc_addresses.is_empty() {
            let cc_line = format!("Cc: {}", msg.cc_addresses.join(", "));
            meta_col = meta_col.push(
                text(cc_line)
                    .size(tokens::BODY_SM.size)
                    .line_height(tokens::BODY_SM.line_height)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_MUTED),
            );
        }

        let timestamp = text(format_message_timestamp(
            &msg.received_at,
            msg.received_at_ms,
        ))
        .size(tokens::LABEL_MD.size)
        .line_height(tokens::LABEL_MD.line_height)
        .font(tokens::LABEL_MD.font)
        .color(tokens::INK_MUTED);

        // Stack full timestamp beneath sender metadata on narrow snap windows to avoid clipping.
        let header_row = if self.window_width < 760.0 {
            meta_col = meta_col.push(timestamp);
            row![avatar, meta_col]
                .spacing(tokens::SPACE_3)
                .align_y(Alignment::Start)
                .width(Fill)
        } else {
            row![avatar, meta_col, timestamp]
                .spacing(tokens::SPACE_3)
                .align_y(Alignment::Start)
                .width(Fill)
        };

        let interactions_enabled = !self.shutting_down && self.modal.is_none();

        let body_el: Element<'a, Message> = match msg.body_state {
            MessageBodyState::Cached => {
                let has_html = msg
                    .raw_html
                    .as_deref()
                    .is_some_and(|h| !h.trim().is_empty());
                if has_html {
                    if self.message_view.plain_text_mode {
                        let plain_text = msg
                            .raw_plain
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(
                                || match self.message_view.html_states.get(&msg.message_id) {
                                    Some(MessageHtmlState::Ready(prepared)) => {
                                        Some(prepared.session.plain_fallback())
                                    }
                                    Some(MessageHtmlState::DegradedPlain(fallback)) => {
                                        Some(fallback.as_str())
                                    }
                                    _ => None,
                                },
                            )
                            .unwrap_or(msg.body_plain.as_str());
                        view_selectable_plain_body(plain_text)
                    } else {
                        match self.message_view.html_states.get(&msg.message_id) {
                            Some(MessageHtmlState::Ready(prepared)) => {
                                let has_blocked_remote =
                                    !prepared.session.remote_image_urls().is_empty()
                                        && !self
                                            .message_view
                                            .allow_remote_images
                                            .contains(&msg.message_id);
                                if has_blocked_remote {
                                    let is_loading = self
                                        .message_view
                                        .loading_remote_images
                                        .contains(&msg.message_id);
                                    let mut controls_row = row![view_load_remote_images_button(
                                        msg.message_id.clone(),
                                        is_loading,
                                        interactions_enabled,
                                        self.is_surface_focus(&SurfaceFocus::MessageView(
                                            MessageViewFocus::LoadImages(msg.message_id.clone())
                                        )),
                                        self.window_width,
                                    )]
                                    .spacing(tokens::SPACE_3)
                                    .align_y(Alignment::Center);
                                    if let Some(notice) =
                                        self.message_view.remote_image_notices.get(&msg.message_id)
                                    {
                                        controls_row = controls_row.push(
                                            text(*notice)
                                                .size(tokens::LABEL_MD.size)
                                                .line_height(tokens::LABEL_MD.line_height)
                                                .font(tokens::LABEL_MD.font)
                                                .color(tokens::INK_MUTED),
                                        );
                                    }
                                    column![
                                        controls_row,
                                        view_html_paper_frame(prepared, self.window_width),
                                    ]
                                    .spacing(tokens::SPACE_2)
                                    .width(Fill)
                                    .into()
                                } else {
                                    view_html_paper_frame(prepared, self.window_width)
                                }
                            }
                            Some(MessageHtmlState::DegradedPlain(fallback)) => {
                                view_selectable_plain_body(fallback.as_str())
                            }
                            Some(MessageHtmlState::Preparing) | None => {
                                view_body_skeleton_lines("Preparing message...")
                            }
                        }
                    }
                } else {
                    view_selectable_plain_body(msg.body_plain.as_str())
                }
            }
            MessageBodyState::HeadersOnly => {
                match self.message_view.body_statuses.get(&msg.message_id) {
                    Some(MessageBodyFetchStatus::Offline) => {
                        container(view_info_banner_with_action(
                            "Offline · Reconnect to load",
                            icons::IconKind::Sync,
                            "Retry",
                            Message::FetchMessageBody {
                                account_id: msg.account_id.clone(),
                                message_id: msg.message_id.clone(),
                            },
                            button_size,
                        ))
                        .max_width(tokens::CANVAS_PROSE_MAX_WIDTH)
                        .width(Fill)
                        .into()
                    }
                    Some(MessageBodyFetchStatus::Failed(err)) => {
                        container(view_info_banner_with_action(
                            err.as_str(),
                            icons::IconKind::Sync,
                            "Retry",
                            Message::FetchMessageBody {
                                account_id: msg.account_id.clone(),
                                message_id: msg.message_id.clone(),
                            },
                            button_size,
                        ))
                        .max_width(tokens::CANVAS_PROSE_MAX_WIDTH)
                        .width(Fill)
                        .into()
                    }
                    Some(MessageBodyFetchStatus::Fetching) | None => {
                        view_body_skeleton_lines("Loading message body...")
                    }
                }
            }
        };

        let mut entry = column![header_row, body_el]
            .spacing(tokens::SPACE_4)
            .width(Fill);
        if !msg.attachments.is_empty() {
            entry =
                entry.push(self.view_message_attachments(msg, interactions_enabled, button_size));
        }
        entry.into()
    }

    /// Quiet plain-text reply dock below the final message with Expand and the sole Send pill.
    fn view_quick_reply_dock(&self, button_size: f32) -> Element<'_, Message> {
        let quick = &self.message_view.quick_reply;
        let draft = quick.draft.as_ref();
        let from_email = draft
            .map(|draft| self.quick_reply_identity_email(draft))
            .unwrap_or("");
        let preparing_without_draft = quick.preparing && draft.is_none();
        let busy = quick.preparing || quick.expand_pending || quick.promoting || quick.sending;
        let enabled = !self.shutting_down && self.modal.is_none() && !busy;
        let focus = quick.focus;

        let mut editor = text_editor(&quick.body)
            .id(quick.body_id.clone())
            .placeholder("Reply")
            .font(tokens::BODY_LG.font)
            .size(tokens::BODY_LG.size)
            .line_height(iced::widget::text::LineHeight::Absolute(
                tokens::BODY_LG.line_height,
            ))
            .padding(Padding {
                top: tokens::SPACE_3,
                bottom: tokens::SPACE_3,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .min_height(120.0)
            .style(quick_reply_body_style);
        if enabled && draft.is_some() {
            editor = editor.on_action(Message::QuickReplyBodyAction);
        }

        let reply_box: Element<'_, Message> = if preparing_without_draft {
            container(
                text("Opening reply")
                    .size(tokens::BODY_SM.size)
                    .line_height(tokens::BODY_SM.line_height)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_MUTED),
            )
            .width(Fill)
            .height(120.0)
            .padding(Padding {
                top: tokens::SPACE_3,
                bottom: tokens::SPACE_3,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(quick_reply_loading_style)
            .into()
        } else {
            column![
                text(from_email)
                    .size(tokens::BODY_SM.size)
                    .line_height(tokens::BODY_SM.line_height)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_MUTED)
                    .width(Fill),
                editor,
            ]
            .spacing(tokens::SPACE_2)
            .width(Fill)
            .into()
        };

        // The dock's own focus state rings the text editor; the surface stop rings the whole
        // reply box so header/Back Tab reachability stays visible without a double ring.
        let reply_box = focus_ring(
            reply_box,
            self.is_surface_focus(&SurfaceFocus::MessageView(MessageViewFocus::QuickReply))
                && focus.is_none(),
        );

        let expand = tooltip_icon_button(
            icons::IconKind::Expand,
            icons::ICON_SIZE,
            button_size,
            "Expand to full composer",
            IconButtonStyle::Triage {
                active: false,
                focused: enabled && focus == Some(QuickReplyFocus::Expand),
                warning_tint: false,
            },
            (enabled && draft.is_some()).then_some(Message::QuickReplyExpand),
            tooltip::Position::Top,
        );

        let saved: Element<'_, Message> = if quick.save_status == ComposerSaveStatus::Saved
            && !quick.dirty
            && !quick.preparing
            && !quick.sending
        {
            text("Saved")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_MUTED)
                .into()
        } else {
            space().into()
        };

        let send_enabled = enabled
            && draft.is_some()
            && quick.pending_leave.is_none()
            && quick.save_status != ComposerSaveStatus::Saving;
        let disabled_reason = if send_enabled {
            None
        } else if quick.sending {
            Some("Sending")
        } else if quick.preparing {
            Some("Preparing reply")
        } else if quick.save_status == ComposerSaveStatus::Saving {
            Some("Saving reply")
        } else if quick.pending_leave.is_some() {
            Some("Leaving")
        } else if draft.is_none() {
            Some("Open a thread first")
        } else {
            None
        };
        let send = send_pill(
            send_enabled,
            quick.sending,
            focus == Some(QuickReplyFocus::Send),
            disabled_reason,
            Message::QuickReplySend,
        );

        let bottom_bar = row![expand, saved, space::horizontal(), send,]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill);

        column![reply_box, bottom_bar]
            .spacing(tokens::SPACE_2)
            .width(Fill)
            .into()
    }

    /// Resolves the dock's matched Sender Identity email, falling back to the account default.
    fn quick_reply_identity_email<'a>(&'a self, draft: &'a LocalDraft) -> &'a str {
        let Some(account) = self
            .snapshot
            .accounts
            .iter()
            .find(|account| account.account_id == draft.account_id)
        else {
            return "";
        };
        let identity = draft
            .sender_identity_id
            .as_ref()
            .and_then(|identity_id| {
                account
                    .sender_identities
                    .iter()
                    .find(|identity| &identity.identity_id == identity_id)
            })
            .or_else(|| {
                account
                    .sender_identities
                    .iter()
                    .find(|identity| identity.is_default)
                    .or_else(|| account.sender_identities.first())
            });
        identity
            .map(|identity| identity.email_address.as_str())
            .unwrap_or("")
    }
}

/// `surface-well` reply box with a `12px` radius; focus turns it white with a `2px` primary ring.
fn quick_reply_body_style(_theme: &iced::Theme, status: text_editor::Status) -> text_editor::Style {
    let (background, border_color, border_width) = match status {
        text_editor::Status::Focused { .. } => (
            tokens::SURFACE_PURE,
            tokens::PRIMARY,
            tokens::FOCUS_RING_WIDTH,
        ),
        text_editor::Status::Hovered => (
            tokens::SURFACE_WELL,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
        text_editor::Status::Active => (
            tokens::SURFACE_WELL,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
        text_editor::Status::Disabled => (
            tokens::SURFACE_WELL,
            tokens::BORDER_HAIRLINE,
            tokens::HAIRLINE_WIDTH,
        ),
    };

    text_editor::Style {
        background: Background::Color(background),
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_MD.into(),
        },
        placeholder: tokens::INK_MUTED,
        value: tokens::INK_PRIMARY,
        selection: tokens::PRIMARY_SOFT,
    }
}

/// Quiet placeholder box shown while the QuickReply row is being created or loaded.
fn quick_reply_loading_style(_theme: &iced::Theme) -> container::Style {
    container::Style {
        background: Some(Background::Color(tokens::SURFACE_WELL)),
        border: Border {
            color: tokens::BORDER_HAIRLINE,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_MD.into(),
        },
        ..container::Style::default()
    }
}

fn build_header_triage_button<'a>(
    control: RowTriageControl,
    active_folder: StandardFolder,
    is_unread: bool,
    is_starred: bool,
    enabled: bool,
    focused: bool,
    button_size: f32,
) -> Element<'a, Message> {
    let action = header_triage_action(control, active_folder, is_unread, is_starred);
    match control {
        RowTriageControl::ToggleRead => {
            let label = if is_unread {
                "Mark read"
            } else {
                "Mark unread"
            };
            tooltip_icon_button(
                icons::IconKind::MarkRead,
                icons::ICON_SIZE,
                button_size,
                label,
                IconButtonStyle::Triage {
                    active: false,
                    focused,
                    warning_tint: false,
                },
                enabled.then_some(Message::ReadingViewTriageRequested(action)),
                tooltip::Position::Bottom,
            )
        }
        RowTriageControl::ToggleStar => {
            let label = if is_starred { "Remove star" } else { "Star" };
            tooltip_icon_button(
                icons::IconKind::Star,
                icons::ICON_SIZE,
                button_size,
                label,
                IconButtonStyle::Triage {
                    active: is_starred,
                    focused,
                    warning_tint: true,
                },
                enabled.then_some(Message::ReadingViewTriageRequested(action)),
                tooltip::Position::Bottom,
            )
        }
        RowTriageControl::Archive => tooltip_icon_button(
            icons::IconKind::Archive,
            icons::ICON_SIZE,
            button_size,
            "Archive",
            IconButtonStyle::Triage {
                active: false,
                focused,
                warning_tint: false,
            },
            enabled.then_some(Message::ReadingViewTriageRequested(action)),
            tooltip::Position::Bottom,
        ),
        RowTriageControl::MarkNotJunk => tooltip_icon_button(
            icons::IconKind::NotJunk,
            icons::ICON_SIZE,
            button_size,
            "Not junk",
            IconButtonStyle::Triage {
                active: false,
                focused,
                warning_tint: false,
            },
            enabled.then_some(Message::ReadingViewTriageRequested(action)),
            tooltip::Position::Bottom,
        ),
        RowTriageControl::Delete => {
            let is_trash = active_folder == StandardFolder::Trash;
            let (label, style) = if is_trash {
                ("Delete permanently", IconButtonStyle::Danger { focused })
            } else {
                (
                    "Move to Trash",
                    IconButtonStyle::Triage {
                        active: false,
                        focused,
                        warning_tint: false,
                    },
                )
            };
            tooltip_icon_button(
                icons::IconKind::Delete,
                icons::ICON_SIZE,
                button_size,
                label,
                style,
                enabled.then_some(Message::ReadingViewTriageRequested(action)),
                tooltip::Position::Bottom,
            )
        }
    }
}

/// Contextual loading status paired with calm skeleton placeholder lines.
fn view_body_skeleton_lines<'a>(label: &'a str) -> Element<'a, Message> {
    container(
        column![view_loading_status(label), view_body_skeleton_lines_only(),]
            .spacing(tokens::SPACE_3)
            .width(Fill),
    )
    .max_width(tokens::CANVAS_PROSE_MAX_WIDTH)
    .width(Fill)
    .into()
}

fn view_thread_loading_skeleton<'a>() -> Element<'a, Message> {
    let title_bar = container(space())
        .width(Fill)
        .max_width(360.0)
        .height(26.0)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_XS.into(),
            },
            ..container::Style::default()
        });
    column![
        view_loading_status("Loading message..."),
        title_bar,
        view_body_skeleton_lines_only(),
    ]
    .spacing(tokens::SPACE_4)
    .width(Fill)
    .into()
}

fn view_body_skeleton_lines_only<'a>() -> Element<'a, Message> {
    let widths = [560.0_f32, 620.0, 480.0, 340.0];
    let mut lines = column![].spacing(tokens::SPACE_3).width(Fill);
    for w in widths {
        lines = lines.push(
            container(space())
                .width(Fill)
                .max_width(w)
                .height(14.0)
                .style(|_theme| container::Style {
                    background: Some(Background::Color(tokens::SURFACE_WELL)),
                    border: Border {
                        color: Color::TRANSPARENT,
                        width: 0.0,
                        radius: tokens::RADIUS_XS.into(),
                    },
                    ..container::Style::default()
                }),
        );
    }
    container(lines)
        .max_width(tokens::CANVAS_PROSE_MAX_WIDTH)
        .width(Fill)
        .into()
}

fn view_empty_thread<'a>() -> Element<'a, Message> {
    container(
        text("Empty")
            .size(tokens::BODY_MD.size)
            .line_height(tokens::BODY_MD.line_height)
            .font(tokens::BODY_MD.font)
            .color(tokens::INK_MUTED),
    )
    .width(Fill)
    .padding(Padding {
        top: tokens::SPACE_8,
        bottom: tokens::SPACE_8,
        left: 0.0,
        right: 0.0,
    })
    .into()
}
