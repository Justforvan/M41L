//! Top-level frameless window chrome, surface dispatch, and modal overlay composition.

use iced::mouse;
use iced::widget::{button, column, container, mouse_area, row, space, stack, text, tooltip};
use iced::{Alignment, Background, Border, Color, Element, Fill, Length, Padding, Shadow, window};

use super::{ActiveSurface, AppState, Message};
use crate::app::widgets;
use crate::theme::{icons, tokens};

impl AppState {
    pub fn view(&self) -> Element<'_, Message> {
        let content = match self.surface {
            ActiveSurface::SignIn => self.view_sign_in(),
            ActiveSurface::Onboarding => self.view_onboarding(),
            ActiveSurface::MailboxList => self.view_mailbox_list(),
            ActiveSurface::MessageView => self.view_message_view(),
            ActiveSurface::Composer => self.view_composer(),
            ActiveSurface::Preferences => self.view_preferences(),
        };

        let surface_base =
            container(content)
                .width(Fill)
                .height(Fill)
                .style(|_theme| container::Style {
                    background: Some(Background::Color(tokens::CANVAS)),
                    text_color: Some(tokens::INK_PRIMARY),
                    ..container::Style::default()
                });

        // Scope modal scrim strictly below the custom title bar so window controls stay responsive.
        let surface_area: Element<'_, Message> = if let Some(modal) = &self.modal {
            stack![surface_base, self.view_modal_overlay(modal)]
                .width(Fill)
                .height(Fill)
                .into()
        } else if self.surface == ActiveSurface::Onboarding
            && let Some(help) = self
                .onboarding
                .as_ref()
                .and_then(|session| session.help.as_ref())
        {
            stack![surface_base, self.view_onboarding_help_overlay(help)]
                .width(Fill)
                .height(Fill)
                .into()
        } else {
            surface_base.into()
        };

        let shell = container(
            column![self.view_title_bar(), surface_area]
                .width(Fill)
                .height(Fill),
        )
        .width(Fill)
        .height(Fill)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::CANVAS)),
            text_color: Some(tokens::INK_PRIMARY),
            ..container::Style::default()
        });

        if self.window_maximized {
            shell.into()
        } else {
            stack![shell, self.view_resize_handles()]
                .width(Fill)
                .height(Fill)
                .into()
        }
    }

    /// Flat `#FFFFFF` Antigravity-style minimal title bar with left `"M41L"` label and right caption controls.
    fn view_title_bar(&self) -> Element<'_, Message> {
        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let bar_height = tokens::title_bar_height(self.window_width);
        let drag_strip = mouse_area(
            container(
                row![
                    text("M41L")
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_SECONDARY),
                    space::horizontal(),
                ]
                .align_y(Alignment::Center)
                .width(Fill)
                .height(Fill),
            )
            .padding(Padding {
                top: 0.0,
                bottom: 0.0,
                left: gutter_x,
                right: tokens::SPACE_2,
            })
            .width(Fill)
            .height(bar_height),
        )
        .on_press(Message::TitleBarPressed);

        let (minimize_label, maximize_label, close_label) =
            titlebar_caption_labels(self.window_maximized);

        let minimize_btn = titlebar_caption_button(
            icons::IconKind::Minimize,
            12.0,
            tokens::INK_SECONDARY,
            Message::TitleBarMinimize,
            titlebar_neutral_button_style,
            minimize_label,
            bar_height,
        );

        let max_icon = if self.window_maximized {
            icons::IconKind::Restore
        } else {
            icons::IconKind::Maximize
        };
        let maximize_btn = titlebar_caption_button(
            max_icon,
            12.0,
            tokens::INK_SECONDARY,
            Message::TitleBarToggleMaximize,
            titlebar_neutral_button_style,
            maximize_label,
            bar_height,
        );

        let close_icon_color = if self.titlebar_close_hovered {
            tokens::ON_PRIMARY
        } else {
            tokens::INK_SECONDARY
        };
        let close_btn = mouse_area(titlebar_caption_button(
            icons::IconKind::Close,
            13.0,
            close_icon_color,
            Message::TitleBarClose,
            titlebar_close_button_style,
            close_label,
            bar_height,
        ))
        .on_enter(Message::TitleBarCloseHovered(true))
        .on_exit(Message::TitleBarCloseHovered(false));

        container(
            row![drag_strip, minimize_btn, maximize_btn, close_btn]
                .align_y(Alignment::Center)
                .width(Fill)
                .height(bar_height),
        )
        .width(Fill)
        .height(bar_height)
        .style(|_theme| container::Style {
            background: Some(Background::Color(tokens::CANVAS)),
            ..container::Style::default()
        })
        .into()
    }

    /// Invisible 8-direction edge/corner resize strips active only while unmaximized.
    fn view_resize_handles(&self) -> Element<'_, Message> {
        let edge = tokens::RESIZE_BORDER_WIDTH;
        let corner = tokens::RESIZE_CORNER_SIZE;
        let make_handle = |direction: window::Direction,
                           cursor: mouse::Interaction,
                           width: Length,
                           height: Length|
         -> Element<'_, Message> {
            mouse_area(space().width(width).height(height))
                .on_press(Message::WindowDragResize(direction))
                .interaction(cursor)
                .into()
        };

        let top_row = row![
            make_handle(
                window::Direction::NorthWest,
                mouse::Interaction::ResizingDiagonallyDown,
                corner.into(),
                edge.into(),
            ),
            make_handle(
                window::Direction::North,
                mouse::Interaction::ResizingVertically,
                Fill,
                edge.into(),
            ),
            make_handle(
                window::Direction::NorthEast,
                mouse::Interaction::ResizingDiagonallyUp,
                corner.into(),
                edge.into(),
            ),
        ]
        .width(Fill)
        .height(edge);

        let middle_row = row![
            make_handle(
                window::Direction::West,
                mouse::Interaction::ResizingHorizontally,
                edge.into(),
                Fill,
            ),
            space().width(Fill).height(Fill),
            make_handle(
                window::Direction::East,
                mouse::Interaction::ResizingHorizontally,
                edge.into(),
                Fill,
            ),
        ]
        .width(Fill)
        .height(Fill);

        let bottom_row = row![
            make_handle(
                window::Direction::SouthWest,
                mouse::Interaction::ResizingDiagonallyUp,
                corner.into(),
                edge.into(),
            ),
            make_handle(
                window::Direction::South,
                mouse::Interaction::ResizingVertically,
                Fill,
                edge.into(),
            ),
            make_handle(
                window::Direction::SouthEast,
                mouse::Interaction::ResizingDiagonallyDown,
                corner.into(),
                edge.into(),
            ),
        ]
        .width(Fill)
        .height(edge);

        column![top_row, middle_row, bottom_row]
            .width(Fill)
            .height(Fill)
            .into()
    }

    pub(super) fn view_error_banner(&self) -> Option<Element<'_, Message>> {
        self.error_banner.as_deref().map(widgets::view_error_banner)
    }
}

fn titlebar_caption_button<'a>(
    kind: icons::IconKind,
    icon_size: f32,
    icon_color: Color,
    on_press: Message,
    style_fn: fn(&iced::Theme, button::Status) -> button::Style,
    label: &'static str,
    bar_height: f32,
) -> Element<'a, Message> {
    let btn = button(
        container(icons::icon(kind, icon_size, icon_color))
            .width(Fill)
            .height(Fill)
            .center_x(Fill)
            .center_y(Fill),
    )
    .width(tokens::TITLE_BAR_BUTTON_WIDTH)
    .height(bar_height)
    .padding(0.0)
    .style(style_fn)
    .on_press(on_press);

    tooltip(
        btn,
        text(label)
            .size(tokens::LABEL_MD.size)
            .line_height(tokens::LABEL_MD.line_height)
            .font(tokens::LABEL_MD.font)
            .color(tokens::INK_PRIMARY),
        tooltip::Position::Bottom,
    )
    .style(|_theme| widgets::icon_tooltip_style())
    .into()
}

/// Caption tooltip labels in visual order: Minimize, Maximize/Restore, Close.
pub(crate) const fn titlebar_caption_labels(
    maximized: bool,
) -> (&'static str, &'static str, &'static str) {
    let middle = if maximized { "Restore" } else { "Maximize" };
    ("Minimize", middle, "Close")
}

fn titlebar_neutral_button_style(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed => {
            Some(Background::Color(tokens::SURFACE_WELL))
        }
        button::Status::Active | button::Status::Disabled => None,
    };
    button::Style {
        background,
        text_color: tokens::INK_SECONDARY,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_NONE.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

fn titlebar_close_button_style(_theme: &iced::Theme, status: button::Status) -> button::Style {
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => {
            (Some(Background::Color(tokens::DANGER)), tokens::ON_PRIMARY)
        }
        button::Status::Active | button::Status::Disabled => (None, tokens::INK_SECONDARY),
    };
    button::Style {
        background,
        text_color,
        border: Border {
            color: Color::TRANSPARENT,
            width: 0.0,
            radius: tokens::RADIUS_NONE.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}
