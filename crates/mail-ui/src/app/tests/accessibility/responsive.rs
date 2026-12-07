//! Responsive token matrix and hit-target floors.

use crate::app::mailbox_list::row_column_split;
use crate::app::preferences::preferences_folder_grid_columns;
use crate::app::view::titlebar_caption_labels;
use crate::theme::tokens;

#[test]
fn folder_grid_and_hit_target_contract_matches_the_v1_floor() {
    assert_eq!(preferences_folder_grid_columns(640.0), 2);
    assert_eq!(preferences_folder_grid_columns(899.0), 2);
    assert_eq!(preferences_folder_grid_columns(900.0), 4);
    assert_eq!(preferences_folder_grid_columns(1400.0), 4);

    // Four 44px triage controls plus spacing and the strip padding fit the 3:2 narrow lane.
    assert_eq!(row_column_split(640.0), (3, 2));
    assert_eq!(row_column_split(720.0), (3, 2));
    assert_eq!(row_column_split(tokens::NARROW_TRIAGE_MAX), (3, 2));
    assert_eq!(row_column_split(tokens::NARROW_TRIAGE_MAX + 1.0), (3, 1));
    assert_eq!(row_column_split(1400.0), (3, 1));
    // Four 38px desktop triage buttons plus spacing still fit the widened 3:2 lane at 764px.
    let content_width = 764.0 - 2.0 * tokens::fluid_gutter_x(764.0) - tokens::SPACE_4;
    let band_width = content_width - 2.0 * tokens::SPACE_1 - tokens::SPACE_3;
    let boundary_lane = band_width * 2.0 / 5.0;
    let desktop_needed =
        4.0 * tokens::ICON_BUTTON_SIZE + 3.0 * tokens::SPACE_1 + 2.0 * tokens::SPACE_1;
    assert!(
        boundary_lane >= desktop_needed,
        "764px lane {boundary_lane} must fit {desktop_needed}"
    );
    let content_width = 640.0 - 2.0 * tokens::fluid_gutter_x(640.0) - tokens::SPACE_4;
    let band_width = content_width - 2.0 * tokens::SPACE_1 - tokens::SPACE_3;
    let narrow_lane = band_width * 2.0 / 5.0;
    let needed = 4.0 * tokens::MIN_TAP_TARGET + 3.0 * tokens::SPACE_1 + 2.0 * tokens::SPACE_1;
    assert!(
        narrow_lane >= needed,
        "narrow triage lane {narrow_lane} must fit {needed}"
    );
    // The 3:1 lane is tightest at its first width (765px) and must still fit four 38px buttons.
    let narrowest_3_to_1 = tokens::NARROW_TRIAGE_MAX + 1.0;
    let content_width =
        narrowest_3_to_1 - 2.0 * tokens::fluid_gutter_x(narrowest_3_to_1) - tokens::SPACE_4;
    let band_width = content_width - 2.0 * tokens::SPACE_1 - tokens::SPACE_3;
    let quarter_lane = band_width / 4.0;
    assert!(
        quarter_lane >= desktop_needed,
        "765px 3:1 lane {quarter_lane} must fit {desktop_needed}"
    );

    assert_eq!(tokens::title_bar_height(640.0), 44.0);
    assert_eq!(tokens::control_height(640.0), 44.0);
    assert_eq!(tokens::tap_height(640.0), iced::Length::Fixed(44.0));
    assert_eq!(
        tokens::tap_padding(640.0, 8.0, tokens::BODY_MD.line_height.0),
        11.0
    );
    assert_eq!(tokens::html_image_max_width(640.0), 540.0);

    // Onboarding: the 440px canvas fits the 640px floor with 20px gutters, and the help modal
    // shrinks to viewport minus 32px.
    assert_eq!(tokens::CANVAS_MAX_AUTH, 440.0);
    assert_eq!(tokens::fluid_gutter_x(640.0), 20.0);
    let floor_canvas = 640.0 - 2.0 * tokens::fluid_gutter_x(640.0);
    assert!(floor_canvas >= tokens::CANVAS_MAX_AUTH);
    let floor_modal = 640.0 - 32.0;
    assert!(tokens::MODAL_MAX_WIDTH <= floor_modal);
}

#[test]
fn caption_buttons_have_tooltips_and_loading_bar_is_static() {
    assert_eq!(
        titlebar_caption_labels(false),
        ("Minimize", "Maximize", "Close")
    );
    assert_eq!(
        titlebar_caption_labels(true),
        ("Minimize", "Restore", "Close")
    );
    assert_eq!(tokens::LOADING_BAR_HEIGHT, 2.0);
}
