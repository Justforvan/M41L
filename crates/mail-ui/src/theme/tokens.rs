//! Centralized `DESIGN.md` Light Calm palette, typography, spacing, radii, and embedded assets.

#![allow(dead_code)]

use iced::font::{Family, Weight};
use iced::theme::Palette;
use iced::{Color, Font, Length, Pixels, Shadow, Theme, Vector, color};

/// Embedded `Plus Jakarta Sans` Regular (`400`) font bytes (`SIL OFL-1.1`).
pub const FONT_PLUS_JAKARTA_REGULAR: &[u8] =
    include_bytes!("../../assets/PlusJakartaSans-Regular.ttf");
/// Embedded `Plus Jakarta Sans` Medium (`500`) font bytes (`SIL OFL-1.1`).
pub const FONT_PLUS_JAKARTA_MEDIUM: &[u8] =
    include_bytes!("../../assets/PlusJakartaSans-Medium.ttf");
/// Embedded `Plus Jakarta Sans` SemiBold (`600`) font bytes (`SIL OFL-1.1`).
pub const FONT_PLUS_JAKARTA_SEMI_BOLD: &[u8] =
    include_bytes!("../../assets/PlusJakartaSans-SemiBold.ttf");
/// Embedded knockout `M41L` brand logo SVG (`viewBox 0 0 260.67 279.17`).
pub const LOGO_SVG_BYTES: &[u8] = include_bytes!("../../assets/m41l-logo.svg");

pub const FONT_FAMILY_SANS: &str = "Plus Jakarta Sans";
pub const FONT_FAMILY_MONO: &str = "Cascadia Mono";

pub const FONT_SANS_REGULAR: Font = Font {
    family: Family::Name(FONT_FAMILY_SANS),
    weight: Weight::Normal,
    ..Font::DEFAULT
};

pub const FONT_SANS_MEDIUM: Font = Font {
    family: Family::Name(FONT_FAMILY_SANS),
    weight: Weight::Medium,
    ..Font::DEFAULT
};

pub const FONT_SANS_SEMI_BOLD: Font = Font {
    family: Family::Name(FONT_FAMILY_SANS),
    weight: Weight::Semibold,
    ..Font::DEFAULT
};

pub const FONT_MONO: Font = Font {
    family: Family::Name(FONT_FAMILY_MONO),
    weight: Weight::Normal,
    ..Font::DEFAULT
};

/// `DESIGN.md` Light Calm color tokens.
pub const CANVAS: Color = color!(0xFFFFFF);
pub const SURFACE_PURE: Color = color!(0xFFFFFF);
pub const SURFACE_WELL: Color = color!(0xF0F2F6);
pub const INK_PRIMARY: Color = color!(0x1A1C1E);
pub const INK_SECONDARY: Color = color!(0x424654);
pub const INK_MUTED: Color = color!(0x5C6170);
pub const BORDER_HAIRLINE: Color = color!(0xE2E4E7);
pub const BORDER_CONTROL: Color = color!(0x818696);
pub const PRIMARY: Color = color!(0x0A67E9);
pub const PRIMARY_STRONG: Color = color!(0x0050BA);
pub const PRIMARY_SOFT: Color = color!(0xEBF3FF);
pub const ON_PRIMARY: Color = color!(0xFFFFFF);
pub const INFO: Color = PRIMARY_STRONG;
pub const INFO_SOFT: Color = PRIMARY_SOFT;
pub const SUCCESS: Color = color!(0x006332);
pub const SUCCESS_SOFT: Color = color!(0xE6F4EC);
pub const WARNING: Color = color!(0x8A5300);
pub const WARNING_SOFT: Color = color!(0xFFF6E5);
pub const DANGER: Color = color!(0xBA1A1A);
pub const DANGER_STRONG: Color = color!(0x93000A);
pub const DANGER_SOFT: Color = color!(0xFFDAD6);
pub const SCRIM: Color = Color::from_rgba(
    0x1A as f32 / 255.0,
    0x1C as f32 / 255.0,
    0x1E as f32 / 255.0,
    0.34,
);

/// Layer 3 elevation shadow reserved exclusively for floating popovers and confirmation modals.
pub const LAYER_3_SHADOW: Shadow = Shadow {
    color: Color::from_rgba(
        0x1A as f32 / 255.0,
        0x1C as f32 / 255.0,
        0x1E as f32 / 255.0,
        0.16,
    ),
    offset: Vector::new(0.0, 12.0),
    blur_radius: 32.0,
};

/// Paired font size, line height, and font weight token.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypeScale {
    pub size: f32,
    pub line_height: Pixels,
    pub font: Font,
}

pub const DISPLAY_LG: TypeScale = TypeScale {
    size: 36.0,
    line_height: Pixels(44.0),
    font: FONT_SANS_SEMI_BOLD,
};
pub const HEADLINE_LG: TypeScale = TypeScale {
    size: 28.0,
    line_height: Pixels(36.0),
    font: FONT_SANS_SEMI_BOLD,
};
pub const HEADLINE_MD: TypeScale = TypeScale {
    size: 22.0,
    line_height: Pixels(30.0),
    font: FONT_SANS_SEMI_BOLD,
};
pub const HEADLINE_SM: TypeScale = TypeScale {
    size: 18.0,
    line_height: Pixels(26.0),
    font: FONT_SANS_SEMI_BOLD,
};
pub const BODY_LG: TypeScale = TypeScale {
    size: 16.0,
    line_height: Pixels(26.0),
    font: FONT_SANS_REGULAR,
};
pub const BODY_MD: TypeScale = TypeScale {
    size: 14.0,
    line_height: Pixels(22.0),
    font: FONT_SANS_REGULAR,
};
pub const BODY_SM: TypeScale = TypeScale {
    size: 13.0,
    line_height: Pixels(19.0),
    font: FONT_SANS_REGULAR,
};
pub const LABEL_LG: TypeScale = TypeScale {
    size: 14.0,
    line_height: Pixels(20.0),
    font: FONT_SANS_MEDIUM,
};
pub const LABEL_MD: TypeScale = TypeScale {
    size: 12.0,
    line_height: Pixels(16.0),
    font: FONT_SANS_MEDIUM,
};
pub const LABEL_SM: TypeScale = TypeScale {
    size: 11.0,
    line_height: Pixels(14.0),
    font: FONT_SANS_SEMI_BOLD,
};
pub const MONO_SM: TypeScale = TypeScale {
    size: 13.0,
    line_height: Pixels(20.0),
    font: FONT_MONO,
};

/// `4px` spacing rhythm and canvas dimensions.
pub const SPACE_1: f32 = 4.0;
pub const SPACE_2: f32 = 8.0;
pub const SPACE_3: f32 = 12.0;
pub const SPACE_4: f32 = 16.0;
pub const SPACE_6: f32 = 24.0;
pub const SPACE_8: f32 = 32.0;
pub const SPACE_10: f32 = 40.0;
pub const SPACE_12: f32 = 48.0;

pub const CANVAS_GUTTER_X: f32 = 32.0;
pub const CANVAS_GUTTER_X_MIN: f32 = 20.0;
pub const CANVAS_GUTTER_X_MAX: f32 = 44.0;
pub const CANVAS_GUTTER_TOP: f32 = 16.0;
pub const TITLE_BAR_HEIGHT: f32 = 34.0;
pub const TITLE_BAR_BUTTON_WIDTH: f32 = 46.0;
pub const RESIZE_BORDER_WIDTH: f32 = 4.0;
pub const RESIZE_CORNER_SIZE: f32 = 8.0;
/// `76ch` plain-text reading prose cap at `16px` Plus Jakarta Sans.
pub const CANVAS_PROSE_MAX_WIDTH: f32 = 668.0;
pub const CANVAS_HTML_FRAME: f32 = 920.0;
pub const HTML_PAPER_MAX_WIDTH: f32 = CANVAS_HTML_FRAME;
pub const CANVAS_MAX_AUTH: f32 = 440.0;
pub const MODAL_MAX_WIDTH: f32 = 420.0;

pub const LOGO_INBOX_WIDTH: f32 = 30.0;
pub const LOGO_INBOX_HEIGHT: f32 = 32.0;
pub const LOGO_AUTH_WIDTH: f32 = 40.0;
pub const LOGO_AUTH_HEIGHT: f32 = 43.0;

pub const MIN_WINDOW_WIDTH: f32 = 640.0;
pub const MIN_WINDOW_HEIGHT: f32 = 480.0;
pub const DEFAULT_WINDOW_WIDTH: f32 = 1040.0;
pub const DEFAULT_WINDOW_HEIGHT: f32 = 720.0;

pub const HAIRLINE_WIDTH: f32 = 1.0;
pub const FOCUS_RING_WIDTH: f32 = 2.0;
pub const FOCUS_RING_OFFSET: f32 = 2.0;
pub const LOADING_BAR_HEIGHT: f32 = 2.0;
pub const MIN_TAP_TARGET: f32 = 44.0;
pub const INPUT_HEIGHT: f32 = 42.0;
pub const ICON_BUTTON_SIZE: f32 = 38.0;
pub const AVATAR_DOT_SIZE: f32 = 28.0;
pub const AVATAR_HEADER_SIZE: f32 = AVATAR_DOT_SIZE;
pub const AVATAR_ROW_SIZE: f32 = 34.0;
pub const UNREAD_DOT_SIZE: f32 = 7.0;
pub const THREAD_ROW_HEIGHT: f32 = 76.0;
pub const THREAD_ROW_STRIDE: f32 = THREAD_ROW_HEIGHT + HAIRLINE_WIDTH;
pub const POPOVER_FOLDER_WIDTH: f32 = 248.0;
pub const POPOVER_ACCOUNT_WIDTH: f32 = 300.0;
pub const PORT_INPUT_WIDTH: f32 = 88.0;
pub const NARROW_SNAP_BREAKPOINT: f32 = 720.0;
/// Row triage keeps the widened `3:2` lane through this width so four 38px buttons fit.
pub const NARROW_TRIAGE_MAX: f32 = 764.0;

/// Responsive tiers: Compact `<= 899`, Standard `900..=1399`, Wide `>= 1400`.
pub const COMPACT_MAX_WIDTH: f32 = 899.0;
pub const STANDARD_MIN_WIDTH: f32 = 900.0;
pub const WIDE_MIN_WIDTH: f32 = 1400.0;

/// Returns `true` for the Compact tier (`<= 899px`), including non-finite fallbacks.
pub fn is_compact_width(window_width: f32) -> bool {
    !window_width.is_finite() || window_width <= COMPACT_MAX_WIDTH
}

/// Returns `44px` hit target on compact snap windows (`<= 720px`), `38px` on standard desktop.
pub fn icon_button_size(window_width: f32) -> f32 {
    if window_width <= NARROW_SNAP_BREAKPOINT {
        MIN_TAP_TARGET
    } else {
        ICON_BUTTON_SIZE
    }
}

/// Returns the custom title bar height: `44px` at `<= 720px`, otherwise the `34px` desktop chrome.
pub fn title_bar_height(window_width: f32) -> f32 {
    if window_width.is_finite() && window_width <= NARROW_SNAP_BREAKPOINT {
        MIN_TAP_TARGET
    } else {
        TITLE_BAR_HEIGHT
    }
}

/// Returns the audited control height: `44px` at `<= 720px`, otherwise the `42px` input height.
pub fn control_height(window_width: f32) -> f32 {
    if window_width.is_finite() && window_width <= NARROW_SNAP_BREAKPOINT {
        MIN_TAP_TARGET
    } else {
        INPUT_HEIGHT
    }
}

/// Height for text-only controls: `44px` fixed at narrow snap widths, natural size above `720px`.
pub fn tap_height(window_width: f32) -> Length {
    if window_width.is_finite() && window_width <= NARROW_SNAP_BREAKPOINT {
        Length::Fixed(MIN_TAP_TARGET)
    } else {
        Length::Shrink
    }
}

/// Vertical padding that reaches a `44px` control at narrow widths while keeping `base` above `720px`.
pub fn tap_padding(window_width: f32, base: f32, line_height: f32) -> f32 {
    if window_width.is_finite() && window_width <= NARROW_SNAP_BREAKPOINT {
        ((MIN_TAP_TARGET - line_height) / 2.0).max(base)
    } else {
        base
    }
}

/// Radii hierarchy tokens.
pub const RADIUS_NONE: f32 = 0.0;
pub const RADIUS_XS: f32 = 6.0;
pub const ROUNDED_XS: f32 = RADIUS_XS;
pub const RADIUS_SM: f32 = 8.0;
pub const RADIUS_MD: f32 = 12.0;
pub const RADIUS_POPOVER: f32 = 14.0;
pub const ROUNDED_POPOVER: f32 = RADIUS_POPOVER;
pub const RADIUS_FULL: f32 = 9999.0;

/// Computes the tiered `DESIGN.md` side gutter: `20` Compact, linear `20 -> 44` across Standard,
/// `44` Wide. Non-finite widths fall back to the `32px` desktop default.
pub fn fluid_gutter_x(window_width: f32) -> f32 {
    if !window_width.is_finite() {
        return CANVAS_GUTTER_X;
    }
    if window_width <= COMPACT_MAX_WIDTH {
        CANVAS_GUTTER_X_MIN
    } else if window_width >= WIDE_MIN_WIDTH {
        CANVAS_GUTTER_X_MAX
    } else {
        let progress = (window_width - STANDARD_MIN_WIDTH) / (WIDE_MIN_WIDTH - STANDARD_MIN_WIDTH);
        CANVAS_GUTTER_X_MIN + progress * (CANVAS_GUTTER_X_MAX - CANVAS_GUTTER_X_MIN)
    }
}

/// Editor HTML image cap: `min(920, window_width - 2*gutter - stream_padding) - paper_padding`.
pub fn html_image_max_width(window_width: f32) -> f32 {
    let paper_padding = SPACE_6 * 2.0;
    if !window_width.is_finite() {
        return HTML_PAPER_MAX_WIDTH - paper_padding;
    }
    let outer =
        HTML_PAPER_MAX_WIDTH.min(window_width - 2.0 * fluid_gutter_x(window_width) - SPACE_3);
    (outer - paper_padding).max(0.0)
}

/// Returns the Iced `Light Calm` application theme built from `DESIGN.md` tokens.
pub fn light_calm_theme() -> Theme {
    Theme::custom(
        "Light Calm",
        Palette {
            background: CANVAS,
            text: INK_PRIMARY,
            primary: PRIMARY,
            success: SUCCESS,
            warning: WARNING,
            danger: DANGER,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linearize(channel: f32) -> f32 {
        let c = channel as f64;
        if c <= 0.03928 {
            (c / 12.92) as f32
        } else {
            ((c + 0.055) / 1.055).powf(2.4) as f32
        }
    }

    fn luminance(color: Color) -> f32 {
        0.2126 * linearize(color.r) + 0.7152 * linearize(color.g) + 0.0722 * linearize(color.b)
    }

    fn contrast(a: Color, b: Color) -> f32 {
        let la = luminance(a);
        let lb = luminance(b);
        let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn embedded_fonts_and_logo_are_valid() {
        for font in [
            FONT_PLUS_JAKARTA_REGULAR,
            FONT_PLUS_JAKARTA_MEDIUM,
            FONT_PLUS_JAKARTA_SEMI_BOLD,
        ] {
            assert!(font.starts_with(&[0x00, 0x01, 0x00, 0x00]));
        }

        let svg_text = std::str::from_utf8(LOGO_SVG_BYTES).expect("logo svg utf8");
        assert!(svg_text.contains("viewBox=\"0 0 260.67 279.17\""));
        assert!(svg_text.contains("fill-rule=\"evenodd\""));
    }

    #[test]
    fn palette_tokens_meet_wcag_aa_contrast() {
        assert!(contrast(INK_PRIMARY, CANVAS) >= 4.5);
        assert!(contrast(INK_SECONDARY, CANVAS) >= 4.5);
        assert!(contrast(INK_MUTED, CANVAS) >= 4.5);
        assert!(contrast(ON_PRIMARY, PRIMARY) >= 4.5);
        assert!(contrast(ON_PRIMARY, PRIMARY_STRONG) >= 4.5);
        assert!(contrast(PRIMARY_STRONG, PRIMARY_SOFT) >= 4.5);
        assert!(contrast(BORDER_CONTROL, CANVAS) >= 3.0);
        assert!(contrast(DANGER, DANGER_SOFT) >= 4.5);
        assert!(contrast(ON_PRIMARY, DANGER) >= 4.5);
        assert!(contrast(ON_PRIMARY, DANGER_STRONG) >= 4.5);
        assert!(contrast(WARNING, WARNING_SOFT) >= 4.5);
        assert!(contrast(SUCCESS, SUCCESS_SOFT) >= 4.5);
        assert!(contrast(INFO, INFO_SOFT) >= 4.5);
    }

    #[test]
    fn layout_tokens_match_design_spine() {
        assert_eq!(CANVAS_PROSE_MAX_WIDTH, 668.0);
        assert_eq!(HTML_PAPER_MAX_WIDTH, 920.0);
        assert_eq!(CANVAS_MAX_AUTH, 440.0);
        assert_eq!(MODAL_MAX_WIDTH, 420.0);
        const { assert!(LAYER_3_SHADOW.blur_radius > 0.0) };
        assert_eq!(LOGO_AUTH_WIDTH, 40.0);
        assert_eq!(LOGO_AUTH_HEIGHT, 43.0);
        assert_eq!(MIN_WINDOW_WIDTH, 640.0);
        assert_eq!(FOCUS_RING_WIDTH, 2.0);
        assert_eq!(FOCUS_RING_OFFSET, 2.0);
        assert_eq!(LOADING_BAR_HEIGHT, 2.0);
        assert_eq!(icon_button_size(640.0), MIN_TAP_TARGET);
        assert_eq!(icon_button_size(720.0), MIN_TAP_TARGET);
        assert_eq!(icon_button_size(721.0), ICON_BUTTON_SIZE);
    }

    #[test]
    fn responsive_tiers_and_gutters_match_the_v1_floor() {
        for (width, expected) in [
            (640.0, 20.0),
            (899.0, 20.0),
            (900.0, 20.0),
            (1150.0, 32.0),
            (1400.0, 44.0),
            (1920.0, 44.0),
        ] {
            assert_eq!(fluid_gutter_x(width), expected, "gutter at {width}");
        }
        assert_eq!(fluid_gutter_x(f32::NAN), CANVAS_GUTTER_X);
        assert_eq!(fluid_gutter_x(f32::INFINITY), CANVAS_GUTTER_X);
        assert!(!is_compact_width(900.0));
        assert!(is_compact_width(899.0));
        assert_eq!(title_bar_height(640.0), MIN_TAP_TARGET);
        assert_eq!(title_bar_height(720.0), MIN_TAP_TARGET);
        assert_eq!(title_bar_height(721.0), TITLE_BAR_HEIGHT);
        assert_eq!(control_height(640.0), MIN_TAP_TARGET);
        assert_eq!(control_height(721.0), INPUT_HEIGHT);
        assert_eq!(
            tap_height(640.0),
            Length::Fixed(MIN_TAP_TARGET),
            "narrow text controls render at 44px"
        );
        assert_eq!(tap_height(721.0), Length::Shrink);
        assert_eq!(tap_padding(640.0, 8.0, 22.0), 11.0);
        assert_eq!(tap_padding(721.0, 8.0, 22.0), 8.0);
    }

    #[test]
    fn html_images_reflow_inside_the_live_paper_width() {
        assert_eq!(html_image_max_width(640.0), 540.0);
        assert_eq!(html_image_max_width(900.0), 800.0);
        assert_eq!(
            html_image_max_width(1400.0),
            HTML_PAPER_MAX_WIDTH - SPACE_12
        );
        assert_eq!(
            html_image_max_width(f32::NAN),
            HTML_PAPER_MAX_WIDTH - SPACE_12
        );
    }

    #[test]
    fn type_scale_line_heights_are_absolute_pixels() {
        use iced::widget::text::LineHeight;

        let scales = [
            ("DISPLAY_LG", DISPLAY_LG, 36.0, 44.0),
            ("HEADLINE_LG", HEADLINE_LG, 28.0, 36.0),
            ("HEADLINE_MD", HEADLINE_MD, 22.0, 30.0),
            ("HEADLINE_SM", HEADLINE_SM, 18.0, 26.0),
            ("BODY_LG", BODY_LG, 16.0, 26.0),
            ("BODY_MD", BODY_MD, 14.0, 22.0),
            ("BODY_SM", BODY_SM, 13.0, 19.0),
            ("LABEL_LG", LABEL_LG, 14.0, 20.0),
            ("LABEL_MD", LABEL_MD, 12.0, 16.0),
            ("LABEL_SM", LABEL_SM, 11.0, 14.0),
            ("MONO_SM", MONO_SM, 13.0, 20.0),
        ];

        for (name, scale, expected_size, expected_px) in scales {
            assert_eq!(scale.size, expected_size, "{name} font size mismatch");
            assert_eq!(
                LineHeight::from(scale.line_height),
                LineHeight::Absolute(Pixels(expected_px)),
                "{name} must convert to LineHeight::Absolute(Pixels({expected_px}))"
            );
            let ratio = expected_px / scale.size;
            assert!(
                (1.0..2.0).contains(&ratio),
                "{name} line-height ratio {ratio} out of sane range [1.0, 2.0)"
            );
        }
    }
}
