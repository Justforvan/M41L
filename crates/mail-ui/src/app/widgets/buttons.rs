//! Shared button styles: pills, icon buttons, triage/danger actions, and disclosures.

use iced::widget::button;
use iced::{Background, Border, Color, Shadow};

use crate::theme::tokens;

pub(in crate::app) fn preset_button_style(
    selected: bool,
    focused: bool,
    status: button::Status,
) -> button::Style {
    if status == button::Status::Disabled {
        return button::Style {
            background: Some(Background::Color(if selected {
                tokens::PRIMARY_SOFT
            } else {
                tokens::SURFACE_WELL
            })),
            text_color: tokens::INK_MUTED,
            border: Border {
                color: if selected {
                    tokens::BORDER_CONTROL
                } else {
                    tokens::BORDER_HAIRLINE
                },
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_SM.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        };
    }

    let background = if selected {
        Some(Background::Color(tokens::PRIMARY_SOFT))
    } else if matches!(status, button::Status::Hovered | button::Status::Pressed) {
        Some(Background::Color(tokens::SURFACE_WELL))
    } else {
        Some(Background::Color(tokens::CANVAS))
    };

    let (border_color, border_width, text_color) = if focused {
        (
            tokens::PRIMARY,
            tokens::FOCUS_RING_WIDTH,
            tokens::INK_PRIMARY,
        )
    } else if selected {
        (
            tokens::PRIMARY,
            tokens::FOCUS_RING_WIDTH,
            tokens::PRIMARY_STRONG,
        )
    } else {
        (
            tokens::BORDER_CONTROL,
            tokens::HAIRLINE_WIDTH,
            tokens::INK_PRIMARY,
        )
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(in crate::app) fn primary_pill_style(status: button::Status) -> button::Style {
    match status {
        button::Status::Disabled => button::Style {
            background: Some(Background::Color(tokens::SURFACE_WELL)),
            text_color: tokens::INK_MUTED,
            border: Border {
                color: tokens::BORDER_CONTROL,
                width: tokens::HAIRLINE_WIDTH,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
        button::Status::Hovered | button::Status::Pressed => button::Style {
            background: Some(Background::Color(tokens::PRIMARY_STRONG)),
            text_color: tokens::ON_PRIMARY,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
        button::Status::Active => button::Style {
            background: Some(Background::Color(tokens::PRIMARY)),
            text_color: tokens::ON_PRIMARY,
            border: Border {
                color: Color::TRANSPARENT,
                width: 0.0,
                radius: tokens::RADIUS_FULL.into(),
            },
            shadow: Shadow::default(),
            snap: true,
        },
    }
}

pub(in crate::app) fn secondary_button_style(status: button::Status) -> button::Style {
    let (background, border_color, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => (
            Some(Background::Color(tokens::SURFACE_WELL)),
            tokens::BORDER_CONTROL,
            tokens::INK_PRIMARY,
        ),
        button::Status::Active => (
            Some(Background::Color(tokens::CANVAS)),
            tokens::BORDER_CONTROL,
            tokens::INK_PRIMARY,
        ),
        button::Status::Disabled => (
            Some(Background::Color(tokens::SURFACE_WELL)),
            tokens::BORDER_HAIRLINE,
            tokens::INK_MUTED,
        ),
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: tokens::HAIRLINE_WIDTH,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(in crate::app) fn icon_button_style(
    active: bool,
    focused: bool,
    status: button::Status,
) -> button::Style {
    let (background, border_color, border_width, text_color) = if active {
        (
            Some(Background::Color(tokens::PRIMARY_SOFT)),
            tokens::PRIMARY,
            tokens::HAIRLINE_WIDTH,
            tokens::PRIMARY_STRONG,
        )
    } else {
        match status {
            button::Status::Hovered | button::Status::Pressed => (
                Some(Background::Color(tokens::SURFACE_WELL)),
                Color::TRANSPARENT,
                0.0,
                tokens::INK_PRIMARY,
            ),
            button::Status::Active => (None, Color::TRANSPARENT, 0.0, tokens::INK_PRIMARY),
            button::Status::Disabled => (None, Color::TRANSPARENT, 0.0, tokens::INK_MUTED),
        }
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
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
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(in crate::app) fn triage_icon_button_style(
    active: bool,
    focused: bool,
    status: button::Status,
) -> button::Style {
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => (
            Some(Background::Color(tokens::SURFACE_PURE)),
            if active {
                tokens::PRIMARY_STRONG
            } else {
                tokens::INK_PRIMARY
            },
        ),
        button::Status::Active => (
            None,
            if active {
                tokens::PRIMARY_STRONG
            } else {
                tokens::INK_PRIMARY
            },
        ),
        button::Status::Disabled => (None, tokens::INK_MUTED),
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(in crate::app) fn danger_icon_button_style(
    focused: bool,
    status: button::Status,
) -> button::Style {
    let (background, text_color) = match status {
        button::Status::Hovered | button::Status::Pressed => {
            (Some(Background::Color(tokens::DANGER_SOFT)), tokens::DANGER)
        }
        button::Status::Active => (None, tokens::DANGER),
        button::Status::Disabled => (None, tokens::INK_MUTED),
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };

    button::Style {
        background,
        text_color,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(in crate::app) fn modal_cancel_button_style(
    focused: bool,
    status: button::Status,
) -> button::Style {
    let mut style = secondary_button_style(status);
    if focused && status != button::Status::Disabled {
        style.border.color = tokens::PRIMARY;
        style.border.width = tokens::FOCUS_RING_WIDTH;
    }
    style
}

pub(in crate::app) fn danger_pill_style(focused: bool, status: button::Status) -> button::Style {
    let background = match status {
        button::Status::Hovered | button::Status::Pressed | button::Status::Disabled => {
            tokens::DANGER_STRONG
        }
        button::Status::Active => tokens::DANGER,
    };
    let (border_color, border_width) = if focused && status != button::Status::Disabled {
        (tokens::PRIMARY, tokens::FOCUS_RING_WIDTH)
    } else {
        (Color::TRANSPARENT, 0.0)
    };

    button::Style {
        background: Some(Background::Color(background)),
        text_color: tokens::ON_PRIMARY,
        border: Border {
            color: border_color,
            width: border_width,
            radius: tokens::RADIUS_FULL.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}

pub(in crate::app) fn disclosure_button_style(status: button::Status) -> button::Style {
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
            radius: tokens::RADIUS_SM.into(),
        },
        shadow: Shadow::default(),
        snap: true,
    }
}
