//! `MailboxList` view builders: header chrome, paginated thread stream, and empty states.

use iced::widget::{
    Svg, button, column, container, row, scrollable, space, stack, svg, text, text_input, tooltip,
};
use iced::{Alignment, Background, Border, Color, Element, Fill, Padding, Shadow};
use mail_core::domain::{MailboxScope, StandardFolder};

use super::thread_row::{
    DraftRowViewState, ThreadRowViewState, view_draft_row, view_skeleton_rows, view_thread_row,
};
use super::{FloatingMenu, MailboxListState, PageNavItem, visible_page_items};
use crate::app::focus::{MAILBOX_SEARCH_ID, MailboxFocus, SurfaceFocus};
use crate::app::modal::FocusTarget;
use crate::app::widgets::{
    IconButtonStyle, account_monogram, focus_ring, hairline_rule, icon_tooltip_style,
    primary_pill_style, quiet_scrollbar_style, quiet_vertical_scrollbar, secondary_button_style,
    tooltip_icon_button, view_loading_status, view_outbox_banner, view_warning_banner,
};
use crate::app::{AppState, Message};
use crate::theme::{icons, tokens};

impl AppState {
    fn mailbox_focused(&self, target: &MailboxFocus) -> bool {
        self.surface_focus.as_ref() == Some(&SurfaceFocus::Mailbox(target.clone()))
    }

    pub(in crate::app) fn view_mailbox_list(&self) -> Element<'_, Message> {
        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let icon_btn_size = tokens::icon_button_size(self.window_width);
        let all_clear = self.is_all_clear_visible();

        let logo_svg = Svg::new(svg::Handle::from_memory(tokens::LOGO_SVG_BYTES))
            .width(tokens::LOGO_INBOX_WIDTH)
            .height(tokens::LOGO_INBOX_HEIGHT)
            .style(|_theme, _status| svg::Style {
                color: Some(tokens::PRIMARY),
            });

        let logo_btn = tooltip(
            button(
                container(logo_svg)
                    .center_x(icon_btn_size)
                    .center_y(icon_btn_size),
            )
            .width(icon_btn_size)
            .height(icon_btn_size)
            .padding(0)
            .style(move |_theme, status| {
                header_trigger_style(self.mailbox_focused(&MailboxFocus::Logo), status)
            })
            .on_press(Message::LogoScrollToTop),
            text("Scroll to top")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_PRIMARY),
            tooltip::Position::Bottom,
        )
        .style(|_theme| icon_tooltip_style());

        let folder_open = matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::FolderDropdown { .. })
        );
        let folder_focused = folder_open
            || matches!(self.restored_focus, Some(FocusTarget::FolderTrigger))
            || self.mailbox_focused(&MailboxFocus::Folder);

        let folder_trigger = button(
            row![
                text(self.mailbox.folder.label())
                    .size(tokens::HEADLINE_LG.size)
                    .line_height(tokens::HEADLINE_LG.line_height)
                    .font(tokens::HEADLINE_LG.font)
                    .color(tokens::INK_PRIMARY),
                icons::icon(
                    icons::IconKind::ChevronDown,
                    icons::ICON_SIZE,
                    tokens::INK_SECONDARY,
                ),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .padding(Padding {
            top: tokens::SPACE_1,
            bottom: tokens::SPACE_1,
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| header_trigger_style(folder_focused, status))
        .on_press(Message::ToggleFolderDropdown);
        // Landing from Onboarding marks the folder heading as the focused element.
        let folder_trigger = focus_ring(folder_trigger, self.mailbox.heading_focused);

        let is_syncing = self.is_active_scope_syncing();

        let sync_btn = tooltip_icon_button(
            icons::IconKind::Sync,
            icons::ICON_SIZE,
            icon_btn_size,
            if is_syncing { "Syncing..." } else { "Sync" },
            IconButtonStyle::Normal {
                active: is_syncing,
                focused: !is_syncing && self.mailbox_focused(&MailboxFocus::Sync),
            },
            (!self.shutting_down && !is_syncing).then_some(Message::ManualSyncRequested),
            tooltip::Position::Bottom,
        );

        let prefs_btn = tooltip_icon_button(
            icons::IconKind::Preferences,
            icons::ICON_SIZE,
            icon_btn_size,
            "Preferences",
            IconButtonStyle::Normal {
                active: false,
                focused: self.mailbox_focused(&MailboxFocus::Preferences),
            },
            Some(Message::OpenPreferences),
            tooltip::Position::Bottom,
        );

        let account_open = matches!(
            self.mailbox.floating_menu,
            Some(FloatingMenu::AccountPopover { .. })
        );
        let account_focused = account_open
            || matches!(self.restored_focus, Some(FocusTarget::AccountTrigger))
            || self.mailbox_focused(&MailboxFocus::Account);

        let (scope_monogram, scope_word) = match &self.mailbox.scope {
            MailboxScope::AllMailboxes => (String::from("A"), String::from("All")),
            MailboxScope::Account(id) => self
                .snapshot
                .accounts
                .iter()
                .find(|a| &a.account_id == id)
                .map(|a| (account_monogram(&a.display_name), a.display_name.clone()))
                .unwrap_or_else(|| (String::from("A"), String::from("All"))),
        };

        let header_avatar = container(
            text(scope_monogram)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::FONT_SANS_SEMI_BOLD)
                .color(tokens::ON_PRIMARY),
        )
        .width(tokens::AVATAR_HEADER_SIZE)
        .height(tokens::AVATAR_HEADER_SIZE)
        .center_x(tokens::AVATAR_HEADER_SIZE)
        .center_y(tokens::AVATAR_HEADER_SIZE)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::PRIMARY)),
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            ..container::Style::default()
        });

        let account_trigger = button(
            row![
                header_avatar,
                text(scope_word)
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font)
                    .color(tokens::INK_PRIMARY),
                icons::icon(
                    icons::IconKind::ChevronDown,
                    icons::ICON_SIZE_SM,
                    tokens::INK_SECONDARY,
                ),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .padding(Padding {
            top: if self.window_width <= tokens::NARROW_SNAP_BREAKPOINT {
                tokens::SPACE_2
            } else {
                tokens::SPACE_1
            },
            bottom: if self.window_width <= tokens::NARROW_SNAP_BREAKPOINT {
                tokens::SPACE_2
            } else {
                tokens::SPACE_1
            },
            left: tokens::SPACE_2,
            right: tokens::SPACE_2,
        })
        .style(move |_theme, status| header_trigger_style(account_focused, status))
        .on_press(Message::ToggleAccountPopover);

        let mut header = row![
            logo_btn,
            folder_trigger,
            space().width(Fill),
            sync_btn,
            prefs_btn,
            account_trigger,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center)
        .width(Fill);

        // Strictly ONE primary Compose CTA visible at a time: hide top-right pill during All Clear.
        if !all_clear {
            header = header.push(compose_pill_button(
                icon_btn_size,
                self.mailbox_focused(&MailboxFocus::Compose),
            ));
        }

        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_4);
        if self.mailbox.folder != StandardFolder::Drafts {
            body = body.push(self.view_search_and_filter_bar());
        }

        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }

        if let Some(label) = self.offline_banner_label() {
            body = body.push(view_warning_banner(label));
        }

        if let Some(item) = self.oldest_unsent_outbox() {
            body = body.push(view_outbox_banner(
                item,
                AppState::outbox_retry_allowed(item),
                self.outbox_retry_focused(&item.outbox_id),
                icon_btn_size,
            ));
        }

        if is_syncing {
            body = body.push(view_loading_status("Syncing..."));
        }

        let main_area = self.view_mailbox_stream_area(icon_btn_size, is_syncing);
        body = body.push(main_area).width(Fill).height(Fill);

        let base = container(body).width(Fill).height(Fill).padding(Padding {
            top: tokens::CANVAS_GUTTER_TOP,
            bottom: tokens::SPACE_6,
            left: gutter_x,
            right: gutter_x,
        });

        if let Some(menu) = self.mailbox.floating_menu {
            stack![base, self.view_floating_menu_overlay(menu)]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            base.into()
        }
    }

    /// Mirrors the stream's skeleton early return so focus stops never target unrendered controls.
    pub(crate) fn mailbox_stream_skeleton_active(&self) -> bool {
        if self.mailbox.folder == StandardFolder::Drafts {
            (!self.mailbox.draft_page_loaded && self.mailbox.draft_page.rows.is_empty())
                || (self.mailbox.draft_page.rows.is_empty()
                    && self.mailbox.draft_page.total_count > 0)
        } else {
            self.is_initial_sync_skeleton_active()
                || (!self.mailbox.page_loaded && self.mailbox.page.rows.is_empty())
                || (self.mailbox.page.rows.is_empty() && self.mailbox.page.total_count > 0)
        }
    }

    fn view_mailbox_stream_area(
        &self,
        icon_btn_size: f32,
        is_syncing: bool,
    ) -> Element<'_, Message> {
        if self.mailbox.folder == StandardFolder::Drafts {
            return self.view_draft_stream_area(icon_btn_size, is_syncing);
        }

        if self.mailbox_skeleton_label().is_some() {
            // AC-36: the syncing skeleton carries role=status and zero visible loading text.
            return column![]
                .spacing(tokens::SPACE_4)
                .width(Fill)
                .height(Fill)
                .push(view_skeleton_rows())
                .into();
        }

        if self.mailbox.page.total_count == 0 {
            if self.mailbox.has_active_filters() {
                let reset_btn = button(
                    text("Reset")
                        .size(tokens::LABEL_LG.size)
                        .line_height(tokens::LABEL_LG.line_height)
                        .font(tokens::LABEL_LG.font)
                        .color(tokens::INK_PRIMARY),
                )
                .height(tokens::tap_height(self.window_width))
                .padding(Padding {
                    top: tokens::SPACE_2,
                    bottom: tokens::SPACE_2,
                    left: tokens::SPACE_4,
                    right: tokens::SPACE_4,
                })
                .style(move |_theme, status| {
                    let mut style = secondary_button_style(status);
                    if self.mailbox_focused(&MailboxFocus::Reset) {
                        style.border.color = tokens::PRIMARY;
                        style.border.width = tokens::FOCUS_RING_WIDTH;
                    }
                    style
                })
                .on_press(Message::ResetMailboxFilters);

                return container(
                    column![
                        text("Empty")
                            .size(tokens::HEADLINE_MD.size)
                            .line_height(tokens::HEADLINE_MD.line_height)
                            .font(tokens::HEADLINE_MD.font)
                            .color(tokens::INK_MUTED),
                        reset_btn,
                    ]
                    .spacing(tokens::SPACE_4)
                    .align_x(Alignment::Center),
                )
                .width(Fill)
                .height(Fill)
                .center_x(Fill)
                .center_y(Fill)
                .into();
            }

            if self.mailbox.folder == StandardFolder::Inbox {
                let quiet_sync = tooltip_icon_button(
                    icons::IconKind::Sync,
                    icons::ICON_SIZE,
                    icon_btn_size,
                    if is_syncing { "Syncing..." } else { "Sync" },
                    IconButtonStyle::Normal {
                        active: is_syncing,
                        focused: !is_syncing && self.mailbox_focused(&MailboxFocus::EmptySync),
                    },
                    (!self.shutting_down && !is_syncing).then_some(Message::ManualSyncRequested),
                    tooltip::Position::Bottom,
                );
                let actions = row![
                    compose_pill_button(
                        tokens::MIN_TAP_TARGET,
                        self.mailbox_focused(&MailboxFocus::Compose)
                    ),
                    quiet_sync
                ]
                .spacing(tokens::SPACE_3)
                .align_y(Alignment::Center);

                return container(
                    column![
                        text("All Clear")
                            .size(tokens::DISPLAY_LG.size)
                            .line_height(tokens::DISPLAY_LG.line_height)
                            .font(tokens::DISPLAY_LG.font)
                            .color(tokens::INK_PRIMARY),
                        actions,
                    ]
                    .spacing(tokens::SPACE_6)
                    .align_x(Alignment::Center),
                )
                .width(Fill)
                .height(Fill)
                .center_x(Fill)
                .center_y(Fill)
                .into();
            }

            return container(
                text("Empty")
                    .size(tokens::HEADLINE_MD.size)
                    .line_height(tokens::HEADLINE_MD.line_height)
                    .font(tokens::HEADLINE_MD.font)
                    .color(tokens::INK_MUTED),
            )
            .width(Fill)
            .height(Fill)
            .center_x(Fill)
            .center_y(Fill)
            .into();
        }

        let show_account_tag = self.mailbox.scope == MailboxScope::AllMailboxes;
        let interactions_enabled =
            self.modal.is_none() && self.mailbox.floating_menu.is_none() && !self.shutting_down;
        let triage_btn_size = icon_btn_size.min(tokens::THREAD_ROW_HEIGHT - tokens::SPACE_2);

        let mut list_col = column![].width(Fill);
        for row_item in &self.mailbox.page.rows {
            let surface_row = matches!(
                &self.surface_focus,
                Some(SurfaceFocus::Mailbox(
                    MailboxFocus::Row(id) | MailboxFocus::RowTriage(id, _)
                )) if id == &row_item.thread_id
            );
            let is_hovered = self.mailbox.hovered_thread.as_ref() == Some(&row_item.thread_id);
            let is_focused = surface_row
                || self.mailbox.focused_thread_row.as_ref() == Some(&row_item.thread_id);
            let focused_control = match &self.surface_focus {
                Some(SurfaceFocus::Mailbox(MailboxFocus::RowTriage(id, control)))
                    if id == &row_item.thread_id =>
                {
                    Some(*control)
                }
                _ if is_focused => self.mailbox.focused_triage_control,
                _ => None,
            };
            list_col = list_col.push(view_thread_row(ThreadRowViewState {
                item: row_item,
                active_folder: self.mailbox.folder,
                show_account_tag,
                show_triage_actions: is_hovered || is_focused,
                row_focused: is_focused,
                focused_control,
                interactions_enabled,
                button_size: triage_btn_size,
                window_width: self.window_width,
            }));
        }

        let padded_list = container(list_col).width(Fill).padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: 0.0,
            right: tokens::SPACE_4,
        });

        let scroll = scrollable(padded_list)
            .id(self.mailbox.scrollable_id.clone())
            .width(Fill)
            .height(Fill)
            .direction(quiet_vertical_scrollbar())
            .style(|_theme, status| quiet_scrollbar_style(status))
            .on_scroll(Message::MailboxScrolled);

        let mut area = column![].spacing(tokens::SPACE_2).width(Fill).height(Fill);
        if self.mailbox.page_loading && !is_syncing {
            area = area.push(view_loading_status("Loading messages..."));
        }
        area = area.push(scroll);
        area = area.push(self.view_pagination_footer(
            self.mailbox.page.offset,
            self.mailbox.page.rows.len(),
            self.mailbox.page.total_count,
            interactions_enabled,
        ));
        area.into()
    }

    fn view_draft_stream_area(&self, icon_btn_size: f32, is_syncing: bool) -> Element<'_, Message> {
        if self.mailbox_stream_skeleton_active() {
            return column![]
                .spacing(tokens::SPACE_4)
                .width(Fill)
                .height(Fill)
                .push(view_skeleton_rows())
                .into();
        }

        if self.mailbox.draft_page.total_count == 0 {
            return container(
                text("Empty")
                    .size(tokens::HEADLINE_MD.size)
                    .line_height(tokens::HEADLINE_MD.line_height)
                    .font(tokens::HEADLINE_MD.font)
                    .color(tokens::INK_MUTED),
            )
            .width(Fill)
            .height(Fill)
            .center_x(Fill)
            .center_y(Fill)
            .into();
        }

        let show_account_tag = self.mailbox.scope == MailboxScope::AllMailboxes;
        let interactions_enabled =
            self.modal.is_none() && self.mailbox.floating_menu.is_none() && !self.shutting_down;

        let mut list_col = column![].width(Fill);
        for row_item in &self.mailbox.draft_page.rows {
            let surface_row = matches!(
                &self.surface_focus,
                Some(SurfaceFocus::Mailbox(
                    MailboxFocus::DraftRow(id) | MailboxFocus::DraftDiscard(id)
                )) if id == &row_item.draft_id
            );
            let is_focused =
                surface_row || self.mailbox.focused_draft_row.as_ref() == Some(&row_item.draft_id);
            let discard_focused = match &self.surface_focus {
                Some(SurfaceFocus::Mailbox(MailboxFocus::DraftDiscard(id)))
                    if id == &row_item.draft_id =>
                {
                    true
                }
                _ => is_focused && self.mailbox.focused_draft_discard,
            };
            list_col = list_col.push(view_draft_row(DraftRowViewState {
                item: row_item,
                show_account_tag,
                row_focused: is_focused,
                discard_focused,
                interactions_enabled,
                button_size: icon_btn_size,
            }));
        }

        let padded_list = container(list_col).width(Fill).padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: 0.0,
            right: tokens::SPACE_4,
        });

        let scroll = scrollable(padded_list)
            .id(self.mailbox.scrollable_id.clone())
            .width(Fill)
            .height(Fill)
            .direction(quiet_vertical_scrollbar())
            .style(|_theme, status| quiet_scrollbar_style(status))
            .on_scroll(Message::MailboxScrolled);

        let mut area = column![].spacing(tokens::SPACE_2).width(Fill).height(Fill);
        if self.mailbox.draft_page_loading && !is_syncing {
            area = area.push(view_loading_status("Loading drafts..."));
        }
        area = area.push(scroll);
        area = area.push(self.view_pagination_footer(
            self.mailbox.draft_page.offset,
            self.mailbox.draft_page.rows.len(),
            self.mailbox.draft_page.total_count,
            interactions_enabled,
        ));
        area.into()
    }

    fn view_pagination_footer(
        &self,
        offset: u64,
        rows_len: usize,
        total_count: u64,
        interactions_enabled: bool,
    ) -> Element<'_, Message> {
        let total_pages = MailboxListState::total_pages_for(total_count).max(1);
        let current = self.mailbox.current_page.min(total_pages - 1);
        let range_label = match MailboxListState::page_item_range(offset, rows_len, total_count) {
            Some((start, end, total)) => format!("{start}-{end} of {total}"),
            None => format!("0 of {total_count}"),
        };
        let page_label = format!("Page {} of {total_pages}", current + 1);

        let prev_enabled = interactions_enabled && current > 0;
        let next_enabled = interactions_enabled && current + 1 < total_pages;

        let prev_btn = button(
            text("Previous")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font),
        )
        .height(tokens::tap_height(self.window_width))
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_3,
            right: tokens::SPACE_3,
        })
        .style(move |_theme, status| {
            let mut style = secondary_button_style(status);
            if self.mailbox_focused(&MailboxFocus::PrevPage) {
                style.border.color = tokens::PRIMARY;
                style.border.width = tokens::FOCUS_RING_WIDTH;
            }
            style
        })
        .on_press_maybe(prev_enabled.then_some(Message::MailboxPrevPage));

        let next_btn = button(
            text("Next")
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font),
        )
        .height(tokens::tap_height(self.window_width))
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_3,
            right: tokens::SPACE_3,
        })
        .style(move |_theme, status| {
            let mut style = secondary_button_style(status);
            if self.mailbox_focused(&MailboxFocus::NextPage) {
                style.border.color = tokens::PRIMARY;
                style.border.width = tokens::FOCUS_RING_WIDTH;
            }
            style
        })
        .on_press_maybe(next_enabled.then_some(Message::MailboxNextPage));

        let mut controls = row![
            text(page_label)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_MUTED),
            prev_btn,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center);

        if total_pages > 1 && self.window_width >= 760.0 {
            for item in visible_page_items(current, total_pages) {
                match item {
                    PageNavItem::Ellipsis => {
                        controls = controls.push(
                            text("...")
                                .size(tokens::LABEL_MD.size)
                                .line_height(tokens::LABEL_MD.line_height)
                                .font(tokens::LABEL_MD.font)
                                .color(tokens::INK_MUTED),
                        );
                    }
                    PageNavItem::Page(page_idx) => {
                        let is_current = page_idx == current;
                        let focused = self.mailbox_focused(&MailboxFocus::Page(page_idx));
                        let page_btn = button(
                            text(format!("{}", page_idx + 1))
                                .size(tokens::LABEL_MD.size)
                                .line_height(tokens::LABEL_MD.line_height)
                                .font(tokens::LABEL_MD.font),
                        )
                        .height(tokens::tap_height(self.window_width))
                        .padding(Padding {
                            top: tokens::SPACE_2,
                            bottom: tokens::SPACE_2,
                            left: tokens::SPACE_3,
                            right: tokens::SPACE_3,
                        })
                        .style(move |_theme, status| {
                            let mut style = pagination_number_style(is_current, status);
                            if focused {
                                style.border.color = tokens::PRIMARY;
                                style.border.width = tokens::FOCUS_RING_WIDTH;
                            }
                            style
                        })
                        .on_press_maybe(
                            (interactions_enabled && !is_current)
                                .then_some(Message::MailboxGoToPage(page_idx)),
                        );
                        controls = controls.push(page_btn);
                    }
                }
            }
        }

        controls = controls.push(next_btn);

        let bar = row![
            text(range_label)
                .size(tokens::LABEL_MD.size)
                .line_height(tokens::LABEL_MD.line_height)
                .font(tokens::LABEL_MD.font)
                .color(tokens::INK_MUTED),
            space::horizontal(),
            controls,
        ]
        .align_y(Alignment::Center)
        .width(Fill)
        .padding(Padding {
            top: tokens::SPACE_3,
            bottom: 0.0,
            left: 0.0,
            right: 0.0,
        });

        column![hairline_rule(), bar].width(Fill).into()
    }

    fn view_search_and_filter_bar(&self) -> Element<'_, Message> {
        let has_raw_query = !self.mailbox.search_query.is_empty();
        let narrow =
            self.window_width.is_finite() && self.window_width <= tokens::NARROW_SNAP_BREAKPOINT;
        let control_h = tokens::control_height(self.window_width);
        let vertical = tokens::tap_padding(self.window_width, 10.0, tokens::BODY_MD.line_height.0);
        let trailing_padding = if has_raw_query {
            if narrow {
                tokens::MIN_TAP_TARGET + tokens::SPACE_1
            } else {
                38.0
            }
        } else {
            tokens::SPACE_3
        };
        let search_input = text_input("Search", &self.mailbox.search_query)
            .id(iced::widget::Id::new(MAILBOX_SEARCH_ID))
            .on_input(Message::SearchQueryChanged)
            .size(tokens::BODY_MD.size)
            .line_height(tokens::BODY_MD.line_height)
            .font(tokens::BODY_MD.font)
            .padding(Padding {
                top: vertical,
                bottom: vertical,
                left: 38.0,
                right: trailing_padding,
            })
            .width(Fill)
            .style(|_theme, status| search_input_style(status));

        let leading_icon = container(icons::icon(
            icons::IconKind::Search,
            icons::ICON_SIZE_SM,
            tokens::INK_MUTED,
        ))
        .height(control_h)
        .center_y(control_h)
        .padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: tokens::SPACE_3,
            right: 0.0,
        });

        let mut search_stack = stack![search_input, leading_icon].width(Fill);
        if has_raw_query {
            let clear_size = if narrow {
                tokens::MIN_TAP_TARGET
            } else {
                tokens::AVATAR_HEADER_SIZE
            };
            let clear_btn = tooltip_icon_button(
                icons::IconKind::Close,
                icons::ICON_SIZE_SM,
                clear_size,
                "Clear search",
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.mailbox_focused(&MailboxFocus::SearchClear),
                },
                Some(Message::ClearSearchQuery),
                tooltip::Position::Bottom,
            );
            let trailing_clear = container(clear_btn)
                .width(Fill)
                .height(control_h)
                .align_right(Fill)
                .center_y(control_h)
                .padding(Padding {
                    top: 0.0,
                    bottom: 0.0,
                    left: 0.0,
                    right: tokens::SPACE_1,
                });
            search_stack = search_stack.push(trailing_clear);
        }

        let unread_active = self.mailbox.unread_only;
        let unread_ink = if unread_active {
            tokens::PRIMARY_STRONG
        } else {
            tokens::INK_SECONDARY
        };
        let unread_font = if unread_active {
            tokens::FONT_SANS_SEMI_BOLD
        } else {
            tokens::LABEL_LG.font
        };
        let unread_dot = container(space())
            .width(tokens::UNREAD_DOT_SIZE)
            .height(tokens::UNREAD_DOT_SIZE)
            .style(move |_theme| container::Style {
                background: Some(Background::Color(if unread_active {
                    tokens::PRIMARY_STRONG
                } else {
                    tokens::PRIMARY
                })),
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: tokens::RADIUS_FULL.into(),
                },
                ..container::Style::default()
            });

        let unread_chip = button(
            row![
                unread_dot,
                text(format!("Unread {}", self.mailbox.page.unread_count))
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(unread_font)
                    .color(unread_ink),
            ]
            .height(Fill)
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .height(control_h)
        .padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: tokens::SPACE_4,
            right: tokens::SPACE_4,
        })
        .style(move |_theme, status| {
            filter_chip_style(
                unread_active,
                self.mailbox_focused(&MailboxFocus::UnreadFilter),
                status,
            )
        })
        .on_press(Message::ToggleUnreadFilter);

        let starred_active = self.mailbox.starred_only;
        let starred_ink = if starred_active {
            tokens::PRIMARY_STRONG
        } else {
            tokens::INK_SECONDARY
        };
        let starred_font = if starred_active {
            tokens::FONT_SANS_SEMI_BOLD
        } else {
            tokens::LABEL_LG.font
        };
        let starred_chip = button(
            row![
                icons::icon(icons::IconKind::Star, icons::ICON_SIZE_SM, starred_ink),
                text("Starred")
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(starred_font)
                    .color(starred_ink),
            ]
            .height(Fill)
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center),
        )
        .height(control_h)
        .padding(Padding {
            top: 0.0,
            bottom: 0.0,
            left: tokens::SPACE_4,
            right: tokens::SPACE_4,
        })
        .style(move |_theme, status| {
            filter_chip_style(
                starred_active,
                self.mailbox_focused(&MailboxFocus::StarredFilter),
                status,
            )
        })
        .on_press(Message::ToggleStarredFilter);

        let control_row = row![search_stack, unread_chip, starred_chip]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill);

        if self.mailbox.has_active_search() {
            column![
                control_row,
                text("90d bodies · all headers")
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font)
                    .color(tokens::INK_MUTED),
            ]
            .spacing(tokens::SPACE_1)
            .width(Fill)
            .into()
        } else {
            control_row.into()
        }
    }
}

fn search_input_style(status: text_input::Status) -> text_input::Style {
    let (bg, border_color, border_width) = match status {
        text_input::Status::Focused { .. } => (
            tokens::SURFACE_PURE,
            tokens::PRIMARY,
            tokens::FOCUS_RING_WIDTH,
        ),
        text_input::Status::Hovered | text_input::Status::Active => (
            tokens::SURFACE_WELL,
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
        ),
        text_input::Status::Disabled => (
            tokens::SURFACE_WELL,
            tokens::BORDER_HAIRLINE,
            tokens::HAIRLINE_WIDTH,
        ),
    };

    text_input::Style {
        background: Background::Color(bg),
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        icon: tokens::INK_MUTED,
        placeholder: tokens::INK_MUTED,
        value: tokens::INK_PRIMARY,
        selection: tokens::PRIMARY_SOFT,
    }
}

pub(crate) fn filter_chip_style(
    active: bool,
    focused: bool,
    status: button::Status,
) -> button::Style {
    let (background, border_color, border_width, text_color) = if active {
        (
            Some(Background::Color(tokens::PRIMARY_SOFT)),
            Color::TRANSPARENT,
            0.0,
            tokens::PRIMARY_STRONG,
        )
    } else {
        match status {
            button::Status::Hovered | button::Status::Pressed => (
                Some(Background::Color(tokens::SURFACE_WELL)),
                tokens::BORDER_CONTROL,
                tokens::HAIRLINE_WIDTH,
                tokens::INK_PRIMARY,
            ),
            button::Status::Active => (
                None,
                tokens::BORDER_CONTROL,
                tokens::HAIRLINE_WIDTH,
                tokens::INK_SECONDARY,
            ),
            button::Status::Disabled => (
                None,
                tokens::BORDER_HAIRLINE,
                tokens::HAIRLINE_WIDTH,
                tokens::INK_MUTED,
            ),
        }
    };
    let (border_color, border_width) = if focused {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (border_color, border_width)
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_FULL.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn compose_pill_button<'a>(height: f32, focused: bool) -> Element<'a, Message> {
    let btn = button(
        row![
            icons::icon(
                icons::IconKind::Compose,
                icons::ICON_SIZE_SM,
                tokens::ON_PRIMARY
            ),
            text("Compose")
                .size(tokens::LABEL_LG.size)
                .line_height(tokens::LABEL_LG.line_height)
                .font(tokens::LABEL_LG.font)
                .color(tokens::ON_PRIMARY),
        ]
        .height(Fill)
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::Center),
    )
    .height(height)
    .padding(Padding {
        top: 0.0,
        bottom: 0.0,
        left: tokens::SPACE_4,
        right: tokens::SPACE_4,
    })
    .style(|_theme, status| primary_pill_style(status))
    .on_press(Message::ComposeRequested);
    // A PRIMARY border on the PRIMARY fill is invisible; the ring belongs outside the pill.
    focus_ring(btn, focused)
}

fn header_trigger_style(focused: bool, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => {
            Some(Background::Color(tokens::SURFACE_WELL))
        }
        button::Status::Active | button::Status::Disabled => None,
    };
    let (border_color, border_width) = if focused {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };
    button::Style {
        background,
        text_color: tokens::INK_PRIMARY,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn pagination_number_style(active: bool, status: button::Status) -> button::Style {
    if active {
        return button::Style {
            background: Some(Background::Color(tokens::PRIMARY_SOFT)),
            text_color: tokens::PRIMARY_STRONG,
            border: Border {
                color: tokens::PRIMARY,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_SM.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        };
    }
    secondary_button_style(status)
}
