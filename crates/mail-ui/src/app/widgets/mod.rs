//! Reusable Light Calm UI widgets and Iced component style functions.

mod banners;
mod buttons;
mod inputs;
mod styles;

pub(super) use self::banners::{
    view_error_banner, view_info_banner_with_action, view_outbox_banner, view_warning_banner,
};
pub(super) use self::buttons::{
    danger_pill_style, disclosure_button_style, modal_cancel_button_style, preset_button_style,
    primary_pill_style, secondary_button_style,
};
// Style probes used by in-crate widget tests keep their historical `widgets::` path.
#[allow(unused_imports)]
pub(super) use self::buttons::{danger_icon_button_style, icon_button_style};
pub(super) use self::inputs::{
    account_monogram, default_identity_badge, field_label, hairline_rule, inline_status_strip,
    input_style, pick_list_menu_style, pick_list_style, tls_mode_row, toggle_switch,
};
pub(super) use self::styles::{
    IconButtonStyle, focus_ring, focus_ring_pill, icon_tooltip_style, quiet_scrollbar_style,
    quiet_vertical_scrollbar, send_pill, tooltip_icon_button, view_loading_status,
};
// Style probes used by in-crate widget tests keep their historical `widgets::` path.
#[allow(unused_imports)]
pub(super) use self::styles::{focus_ring_pill_style, focus_ring_style};
