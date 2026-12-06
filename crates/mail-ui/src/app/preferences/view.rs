//! Mailbox Preferences view builders (accounts, identities, folders, sync).

use std::collections::BTreeSet;

use iced::widget::{
    button, column, container, pick_list, row, scrollable, space, text, text_input, tooltip,
};
use iced::{Alignment, Element, Fill, Padding};
use mail_core::domain::{
    AccountSummary, StandardFolder, SyncConnectivity, SyncInterval,
};
use mail_core::presets::preset_for;

use super::{AccountPickerOption, AccountRowStatus};
use crate::app::focus::{
    PreferencesFocus, SurfaceFocus, identity_input_id,
};
use crate::app::widgets::{
    IconButtonStyle, default_identity_badge, field_label, focus_ring, hairline_rule,
    inline_status_strip, input_style, pick_list_menu_style, pick_list_style, preset_button_style,
    quiet_scrollbar_style, quiet_vertical_scrollbar, secondary_button_style, toggle_switch,
    tooltip_icon_button,
};
use crate::app::{AppState, FocusTarget, Message};
use crate::theme::{icons, tokens};

/// Folders grid columns: `2` in Compact (`<= 899`) for a 2x2 grid, `4` at Standard/Wide.
pub(crate) fn preferences_folder_grid_columns(window_width: f32) -> usize {
    if tokens::is_compact_width(window_width) {
        2
    } else {
        4
    }
}

impl AppState {
    fn preferences_focused(&self, target: &PreferencesFocus) -> bool {
        self.surface_focus.as_ref() == Some(&SurfaceFocus::Preferences(target.clone()))
    }

    pub(crate) fn view_preferences(&self) -> Element<'_, Message> {
        let icon_btn_size = tokens::icon_button_size(self.window_width);
        let modal_open = self.modal.is_some();
        let inspecting = self.inspecting_removal.is_some();

        let back_btn = tooltip_icon_button(
            icons::IconKind::Back,
            icons::ICON_SIZE,
            icon_btn_size,
            "Back",
            IconButtonStyle::Normal {
                active: false,
                focused: self.preferences_focused(&PreferencesFocus::Back),
            },
            (!modal_open).then_some(Message::BackToInbox),
            tooltip::Position::Bottom,
        );

        let header = row![
            back_btn,
            text("Preferences")
                .size(tokens::HEADLINE_LG.size)
                .line_height(tokens::HEADLINE_LG.line_height)
                .font(tokens::HEADLINE_LG.font)
                .color(tokens::INK_PRIMARY),
        ]
        .spacing(tokens::SPACE_3)
        .align_y(Alignment::Center)
        .width(Fill);

        let add_account_btn = tooltip_icon_button(
            icons::IconKind::Add,
            icons::ICON_SIZE,
            icon_btn_size,
            "Add account",
            IconButtonStyle::Normal {
                active: false,
                focused: self.preferences_focused(&PreferencesFocus::AddAccount),
            },
            (!modal_open).then_some(Message::OpenAddAccount),
            tooltip::Position::Bottom,
        );

        let accounts_header = row![
            text("Accounts")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
            add_account_btn,
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        let mut accounts_col = column![accounts_header, hairline_rule()]
            .spacing(tokens::SPACE_3)
            .width(Fill);

        for acct in &self.snapshot.accounts {
            let from_email = acct
                .sender_identities
                .iter()
                .find(|id| id.is_default)
                .or_else(|| acct.sender_identities.first())
                .map(|id| id.email_address.as_str())
                .unwrap_or(acct.imap_username.as_str());
            let provider_label = preset_for(acct.provider_kind).label;
            let is_testing = self.testing_accounts.contains_key(&acct.account_id);
            let is_expanded = self.expanded_identities.contains(&acct.account_id);
            let remove_disabled = self.shutting_down || modal_open || inspecting;
            let remove_focused = !modal_open
                && self.restored_focus.as_ref()
                    == Some(&FocusTarget::RemoveAccountButton(acct.account_id.clone()));

            let test_btn = tooltip_icon_button(
                icons::IconKind::Test,
                icons::ICON_SIZE,
                icon_btn_size,
                "Test",
                IconButtonStyle::Normal {
                    active: false,
                    focused: self.preferences_focused(&PreferencesFocus::Test(
                        acct.account_id.clone(),
                    )),
                },
                (!is_testing && !modal_open)
                    .then(|| Message::TestAccountConnection(acct.account_id.clone())),
                tooltip::Position::Bottom,
            );

            let edit_btn = button(
                text("Edit")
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
            .style({
                let focused =
                    self.preferences_focused(&PreferencesFocus::Edit(acct.account_id.clone()));
                move |_theme, status| {
                    let mut style = secondary_button_style(status);
                    if focused {
                        style.border.color = tokens::PRIMARY;
                        style.border.width = tokens::FOCUS_RING_WIDTH;
                    }
                    style
                }
            })
            .on_press_maybe(
                (!modal_open).then(|| Message::OpenEditAccount(acct.account_id.clone())),
            );

            let identities_btn = tooltip_icon_button(
                icons::IconKind::Identities,
                icons::ICON_SIZE,
                icon_btn_size,
                "Identities",
                IconButtonStyle::Normal {
                    active: is_expanded,
                    focused: self.preferences_focused(&PreferencesFocus::Identities(
                        acct.account_id.clone(),
                    )),
                },
                (!modal_open).then(|| Message::ToggleIdentities(acct.account_id.clone())),
                tooltip::Position::Bottom,
            );

            let remove_btn = tooltip_icon_button(
                icons::IconKind::Delete,
                icons::ICON_SIZE,
                icon_btn_size,
                "Remove",
                IconButtonStyle::Danger {
                    focused: remove_focused
                        || self.preferences_focused(&PreferencesFocus::Remove(
                            acct.account_id.clone(),
                        )),
                },
                (!remove_disabled)
                    .then(|| Message::RequestRemoveAccount(acct.account_id.clone())),
                tooltip::Position::Bottom,
            );

            let acct_row = row![
                column![
                    row![
                        text(acct.display_name.as_str())
                            .size(tokens::LABEL_LG.size)
                            .line_height(tokens::LABEL_LG.line_height)
                            .font(tokens::LABEL_LG.font)
                            .color(tokens::INK_PRIMARY),
                        text(provider_label)
                            .size(tokens::LABEL_MD.size)
                            .line_height(tokens::LABEL_MD.line_height)
                            .font(tokens::LABEL_MD.font)
                            .color(tokens::INK_MUTED),
                    ]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Center),
                    text(from_email)
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                ]
                .spacing(tokens::SPACE_1)
                .width(Fill),
                row![test_btn, edit_btn, identities_btn, remove_btn]
                    .spacing(tokens::SPACE_2)
                    .align_y(Alignment::Center),
            ]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill);

            let mut row_block = column![acct_row].spacing(tokens::SPACE_2).width(Fill);

            if is_testing {
                row_block = row_block.push(
                    text("Testing...")
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_MUTED),
                );
            } else if let Some(status) = self.account_statuses.get(&acct.account_id) {
                let status_view = match status {
                    AccountRowStatus::Connected => inline_status_strip(
                        icons::IconKind::Check,
                        "Connected",
                        tokens::SUCCESS,
                        tokens::SUCCESS_SOFT,
                    ),
                    AccountRowStatus::Error(err_msg) => inline_status_strip(
                        icons::IconKind::Alert,
                        err_msg.as_str(),
                        tokens::DANGER,
                        tokens::DANGER_SOFT,
                    ),
                };
                row_block = row_block.push(status_view);
            } else if self
                .sync_statuses
                .get(&acct.account_id)
                .is_some_and(|s| s.missing_credentials)
            {
                row_block = row_block.push(inline_status_strip(
                    icons::IconKind::Alert,
                    "Missing credentials",
                    tokens::DANGER,
                    tokens::DANGER_SOFT,
                ));
            }

            if is_expanded {
                row_block = row_block.push(self.view_identities_disclosure(acct, icon_btn_size));
            }

            accounts_col = accounts_col.push(row_block).push(hairline_rule());
        }

        let gutter_x = tokens::fluid_gutter_x(self.window_width);
        let mut body = column![header, hairline_rule()].spacing(tokens::SPACE_6);
        if let Some(banner) = self.view_error_banner() {
            body = body.push(banner);
        }
        body = body.push(accounts_col);
        if let Some(folders_section) = self.view_folders_section(modal_open) {
            body = body.push(folders_section);
        }
        if !self.snapshot.accounts.is_empty() {
            body = body.push(self.view_sync_section(modal_open));
            body = body.push(self.view_notifications_section(modal_open));
        }
        let body = body.width(Fill);

        scrollable(
            container(body).width(Fill).padding(Padding {
                top: tokens::CANVAS_GUTTER_TOP,
                bottom: tokens::SPACE_12,
                left: gutter_x,
                right: gutter_x + tokens::SPACE_3,
            }),
        )
        .width(Fill)
        .height(Fill)
        .direction(quiet_vertical_scrollbar())
        .style(|_theme, status| quiet_scrollbar_style(status))
        .into()
    }

    fn view_identities_disclosure<'a>(
        &'a self,
        acct: &'a AccountSummary,
        icon_btn_size: f32,
    ) -> Element<'a, Message> {
        let draft = self.identity_drafts.get(&acct.account_id);
        let draft_name = draft.map(|d| d.display_name.as_str()).unwrap_or("");
        let draft_email = draft.map(|d| d.email_address.as_str()).unwrap_or("");
        let draft_error = draft.and_then(|d| d.error.as_deref());
        let draft_busy = draft.is_some_and(|d| d.busy) || self.modal.is_some();

        let mut disclosure = column![
            hairline_rule(),
            text("Identities")
                .size(tokens::LABEL_SM.size)
                .line_height(tokens::LABEL_SM.line_height)
                .font(tokens::LABEL_SM.font)
                .color(tokens::INK_MUTED),
        ]
        .spacing(tokens::SPACE_2)
        .width(Fill);

        for ident in &acct.sender_identities {
            let mut ident_row = row![
                column![
                    text(ident.display_name.as_str())
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(tokens::INK_PRIMARY),
                    text(ident.email_address.as_str())
                        .size(tokens::BODY_SM.size)
                        .line_height(tokens::BODY_SM.line_height)
                        .font(tokens::BODY_SM.font)
                        .color(tokens::INK_SECONDARY),
                ]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill);

            if ident.is_default {
                ident_row = ident_row.push(default_identity_badge());
            } else {
                let set_default_focused = self.preferences_focused(
                    &PreferencesFocus::SetDefault(
                        acct.account_id.clone(),
                        ident.identity_id.clone(),
                    ),
                );
                let set_default_btn = button(
                    text("Set default")
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font),
                )
                .height(tokens::tap_height(self.window_width))
                .padding(Padding {
                    top: tokens::SPACE_1,
                    bottom: tokens::SPACE_1,
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(move |_theme, status| {
                    let mut style = secondary_button_style(status);
                    if set_default_focused {
                        style.border.color = tokens::PRIMARY;
                        style.border.width = tokens::FOCUS_RING_WIDTH;
                    }
                    style
                })
                .on_press_maybe((!draft_busy).then(|| {
                    Message::SetDefaultIdentity(
                        acct.account_id.clone(),
                        ident.identity_id.clone(),
                    )
                }));

                let delete_btn = tooltip_icon_button(
                    icons::IconKind::Delete,
                    icons::ICON_SIZE_SM,
                    icon_btn_size,
                    "Delete",
                    IconButtonStyle::Danger {
                        focused: self.preferences_focused(&PreferencesFocus::DeleteIdentity(
                            acct.account_id.clone(),
                            ident.identity_id.clone(),
                        )),
                    },
                    (!draft_busy).then(|| {
                        Message::DeleteIdentity(
                            acct.account_id.clone(),
                            ident.identity_id.clone(),
                        )
                    }),
                    tooltip::Position::Bottom,
                );

                ident_row = ident_row.push(
                    row![set_default_btn, delete_btn]
                        .spacing(tokens::SPACE_2)
                        .align_y(Alignment::Center),
                );
            }

            disclosure = disclosure.push(ident_row).push(hairline_rule());
        }

        if let Some(err_msg) = draft_error {
            disclosure = disclosure.push(inline_status_strip(
                icons::IconKind::Alert,
                err_msg,
                tokens::DANGER,
                tokens::DANGER_SOFT,
            ));
        }

        let acct_id_name = acct.account_id.clone();
        let acct_id_email = acct.account_id.clone();
        let acct_id_btn = acct.account_id.clone();
        let vertical = tokens::tap_padding(
            self.window_width,
            tokens::SPACE_2,
            tokens::BODY_MD.line_height.0,
        );
        let name_id = identity_input_id("name", &acct.account_id);
        let email_id = identity_input_id("email", &acct.account_id);
        let name_focused = self.preferences_focused(&PreferencesFocus::IdentityName(
            acct.account_id.clone(),
        ));
        let email_focused = self.preferences_focused(&PreferencesFocus::IdentityEmail(
            acct.account_id.clone(),
        ));

        let mut name_input = text_input("", draft_name)
            .id(name_id)
            .font(tokens::BODY_MD.font)
            .size(tokens::BODY_MD.size)
            .padding(Padding {
                top: vertical,
                bottom: vertical,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| input_style(status));
        if !draft_busy {
            name_input = name_input
                .on_input(move |val| Message::IdentityDraftNameChanged(acct_id_name.clone(), val));
        }

        let mut email_input = text_input("alias@domain.example", draft_email)
            .id(email_id)
            .font(tokens::BODY_MD.font)
            .size(tokens::BODY_MD.size)
            .padding(Padding {
                top: vertical,
                bottom: vertical,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| input_style(status));
        if !draft_busy {
            email_input = email_input
                .on_input(move |val| {
                    Message::IdentityDraftEmailChanged(acct_id_email.clone(), val)
                });
        }

        let add_focused =
            self.preferences_focused(&PreferencesFocus::AddIdentity(acct.account_id.clone()));
        let add_btn = button(
            container(
                text("Add")
                    .size(tokens::LABEL_MD.size)
                    .line_height(tokens::LABEL_MD.line_height)
                    .font(tokens::LABEL_MD.font),
            )
            .center_x(Fill)
            .center_y(Fill),
        )
        .height(tokens::control_height(self.window_width))
        .padding(Padding {
            top: tokens::SPACE_2,
            bottom: tokens::SPACE_2,
            left: tokens::SPACE_4,
            right: tokens::SPACE_4,
        })
        .style(move |_theme, status| {
            let mut style = secondary_button_style(status);
            if add_focused {
                style.border.color = tokens::PRIMARY;
                style.border.width = tokens::FOCUS_RING_WIDTH;
            }
            style
        })
        .on_press_maybe((!draft_busy).then(|| Message::AddIdentitySubmitted(acct_id_btn)));

        let add_row = row![
            column![field_label("Name"), focus_ring(name_input, name_focused)]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            column![field_label("From"), focus_ring(email_input, email_focused)]
                .spacing(tokens::SPACE_1)
                .width(Fill),
            add_btn,
        ]
        .spacing(tokens::SPACE_2)
        .align_y(Alignment::End)
        .width(Fill);

        disclosure = disclosure.push(add_row);

        container(disclosure)
            .width(Fill)
            .padding(Padding {
                top: tokens::SPACE_1,
                bottom: tokens::SPACE_2,
                left: tokens::SPACE_6,
                right: 0.0,
            })
            .into()
    }

    fn view_folders_section(&self, modal_open: bool) -> Option<Element<'_, Message>> {
        let acct = self.selected_folders_account_summary()?;
        let mut header = row![
            text("Folders")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            space().width(Fill),
        ]
        .align_y(Alignment::Center)
        .width(Fill);

        // Disclose Account selector only when >= 2 Accounts exist.
        if self.snapshot.accounts.len() >= 2 {
            if modal_open {
                header = header.push(
                    container(
                        text(acct.display_name.as_str())
                            .size(tokens::LABEL_MD.size)
                            .font(tokens::LABEL_MD.font)
                            .color(tokens::INK_MUTED),
                    )
                    .padding(Padding {
                        top: tokens::SPACE_2,
                        bottom: tokens::SPACE_2,
                        left: tokens::SPACE_3,
                        right: tokens::SPACE_3,
                    }),
                );
            } else {
                let options: Vec<AccountPickerOption> = self
                    .snapshot
                    .accounts
                    .iter()
                    .map(|a| AccountPickerOption {
                        account_id: a.account_id.clone(),
                        label: a.display_name.clone(),
                    })
                    .collect();
                let selected = Some(AccountPickerOption {
                    account_id: acct.account_id.clone(),
                    label: acct.display_name.clone(),
                });
                let picker = pick_list(options, selected, |opt| {
                    Message::SelectFoldersAccount(opt.account_id)
                })
                .text_size(tokens::LABEL_MD.size)
                .font(tokens::LABEL_MD.font)
                .padding(Padding {
                    top: tokens::tap_padding(
                        self.window_width,
                        tokens::SPACE_2,
                        tokens::LABEL_MD.line_height.0,
                    ),
                    bottom: tokens::tap_padding(
                        self.window_width,
                        tokens::SPACE_2,
                        tokens::LABEL_MD.line_height.0,
                    ),
                    left: tokens::SPACE_3,
                    right: tokens::SPACE_3,
                })
                .style(|_theme, status| pick_list_style(status))
                .menu_style(|_theme| pick_list_menu_style());
                header = header.push(focus_ring(
                    picker,
                    self.preferences_focused(&PreferencesFocus::FoldersAccount),
                ));
            }
        }

        let preset = preset_for(acct.provider_kind).folder_fallbacks;
        let mut base_options: BTreeSet<String> = acct
            .remote_folders
            .iter()
            .filter(|name| !name.eq_ignore_ascii_case("INBOX"))
            .cloned()
            .collect();
        for fallback in [preset.sent, preset.archive, preset.trash, preset.junk] {
            if !fallback.is_empty() && !fallback.eq_ignore_ascii_case("INBOX") {
                base_options.insert(fallback.to_owned());
            }
        }
        for mapping in &acct.folder_mappings {
            if mapping.standard_folder != StandardFolder::Inbox
                && !mapping.remote_folder_name.eq_ignore_ascii_case("INBOX")
            {
                base_options.insert(mapping.remote_folder_name.clone());
            }
        }
        let all_options: Vec<String> = base_options.into_iter().collect();

        let make_dropdown = |folder: StandardFolder| -> Element<'_, Message> {
            let current = acct
                .folder_mappings
                .iter()
                .find(|m| m.standard_folder == folder)
                .map(|m| m.remote_folder_name.clone())
                .or_else(|| {
                    let fb = match folder {
                        StandardFolder::Sent => preset.sent,
                        StandardFolder::Archive => preset.archive,
                        StandardFolder::Trash => preset.trash,
                        StandardFolder::Junk => preset.junk,
                        StandardFolder::Inbox | StandardFolder::Drafts => "",
                    };
                    (!fb.is_empty()).then(|| fb.to_owned())
                });
            let acct_id = acct.account_id.clone();
            let focused = self.preferences_focused(&PreferencesFocus::FolderPicker(folder));
            let vertical = tokens::tap_padding(
                self.window_width,
                tokens::SPACE_2,
                tokens::BODY_SM.line_height.0,
            );
            let picker = pick_list(all_options.clone(), current, move |selected_remote| {
                Message::SetFolderMapping(acct_id.clone(), folder, selected_remote)
            })
            .placeholder("Select folder")
            .width(Fill)
            .text_size(tokens::BODY_SM.size)
            .font(tokens::BODY_SM.font)
            .padding(Padding {
                top: vertical,
                bottom: vertical,
                left: tokens::SPACE_3,
                right: tokens::SPACE_3,
            })
            .style(|_theme, status| pick_list_style(status))
            .menu_style(|_theme| pick_list_menu_style());

            let control: Element<'_, Message> = if modal_open {
                container(
                    text(
                        acct.folder_mappings
                            .iter()
                            .find(|m| m.standard_folder == folder)
                            .map(|m| m.remote_folder_name.as_str())
                            .unwrap_or("Unmapped"),
                    )
                    .size(tokens::BODY_SM.size)
                    .font(tokens::BODY_SM.font)
                    .color(tokens::INK_MUTED),
                )
                .padding(tokens::SPACE_2)
                .width(Fill)
                .into()
            } else {
                focus_ring(picker, focused)
            };

            column![field_label(folder.label()), control]
                .spacing(tokens::SPACE_1)
                .width(Fill)
                .into()
        };

        let grid: Element<'_, Message> = if preferences_folder_grid_columns(self.window_width) == 2 {
            column![
                row![
                    make_dropdown(StandardFolder::Sent),
                    make_dropdown(StandardFolder::Archive),
                ]
                .spacing(tokens::SPACE_3)
                .width(Fill),
                row![
                    make_dropdown(StandardFolder::Trash),
                    make_dropdown(StandardFolder::Junk),
                ]
                .spacing(tokens::SPACE_3)
                .width(Fill),
            ]
            .spacing(tokens::SPACE_3)
            .width(Fill)
            .into()
        } else {
            row![
                make_dropdown(StandardFolder::Sent),
                make_dropdown(StandardFolder::Archive),
                make_dropdown(StandardFolder::Trash),
                make_dropdown(StandardFolder::Junk),
            ]
            .spacing(tokens::SPACE_3)
            .width(Fill)
            .into()
        };

        let mut section = column![header, hairline_rule(), grid]
            .spacing(tokens::SPACE_3)
            .width(Fill);

        if let Some(err_msg) = self.folder_mapping_error.as_deref() {
            section = section.push(inline_status_strip(
                icons::IconKind::Alert,
                err_msg,
                tokens::DANGER,
                tokens::DANGER_SOFT,
            ));
        }

        Some(section.into())
    }

    fn view_sync_section(&self, modal_open: bool) -> Element<'_, Message> {
        let mut section = column![
            text("Sync")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            hairline_rule(),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill);

        for acct in &self.snapshot.accounts {
            let status_note = self.sync_statuses.get(&acct.account_id).and_then(|s| {
                if s.missing_credentials {
                    Some(("Missing credentials", tokens::DANGER))
                } else {
                    match s.connectivity {
                        SyncConnectivity::Syncing => Some(("Syncing", tokens::PRIMARY_STRONG)),
                        SyncConnectivity::Offline => Some(("Offline", tokens::WARNING)),
                        SyncConnectivity::ManualPaused => Some(("Paused", tokens::INK_MUTED)),
                        SyncConnectivity::Online => None,
                    }
                }
            });

            let mut left = row![
                text(acct.display_name.as_str())
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font)
                    .color(tokens::INK_PRIMARY),
            ]
            .spacing(tokens::SPACE_2)
            .align_y(Alignment::Center)
            .width(Fill);

            if let Some((note, color)) = status_note {
                left = left.push(
                    text(note)
                        .size(tokens::LABEL_MD.size)
                        .line_height(tokens::LABEL_MD.line_height)
                        .font(tokens::LABEL_MD.font)
                        .color(color),
                );
            }

            let mut cadence_row = row![].spacing(tokens::SPACE_1).align_y(Alignment::Center);
            for interval in SyncInterval::ALL {
                let active = acct.sync_interval == interval;
                let acct_id = acct.account_id.clone();
                let focus_id = acct.account_id.clone();
                let focused =
                    self.preferences_focused(&PreferencesFocus::SyncInterval(focus_id, interval));
                let btn = button(
                    text(interval.label())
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
                .style(move |_theme, status| preset_button_style(active, focused, status))
                .on_press_maybe(
                    (!modal_open && !self.shutting_down)
                        .then(|| Message::SetSyncInterval(acct_id, interval)),
                );
                cadence_row = cadence_row.push(btn);
            }

            let sync_row = row![left, cadence_row]
                .spacing(tokens::SPACE_3)
                .align_y(Alignment::Center)
                .width(Fill);

            section = section.push(sync_row).push(hairline_rule());
        }

        section.into()
    }

    fn view_notifications_section(&self, modal_open: bool) -> Element<'_, Message> {
        let disabled = modal_open || self.shutting_down;
        let row_style = |label: String, on: bool, focused: bool, message: Message| {
            row![
                text(label)
                    .size(tokens::LABEL_LG.size)
                    .line_height(tokens::LABEL_LG.line_height)
                    .font(tokens::LABEL_LG.font)
                    .color(tokens::INK_PRIMARY),
                space().width(Fill),
                focus_ring(
                    toggle_switch(on, (!disabled).then_some(message)),
                    focused
                ),
            ]
            .spacing(tokens::SPACE_3)
            .align_y(Alignment::Center)
            .width(Fill)
        };

        let mut section = column![
            text("Notifications")
                .size(tokens::HEADLINE_SM.size)
                .line_height(tokens::HEADLINE_SM.line_height)
                .font(tokens::HEADLINE_SM.font)
                .color(tokens::INK_PRIMARY),
            hairline_rule(),
            row_style(
                String::from("All"),
                self.snapshot.settings.global_notifications_enabled,
                self.preferences_focused(&PreferencesFocus::GlobalNotifications),
                Message::SetGlobalNotificationsEnabled(
                    !self.snapshot.settings.global_notifications_enabled,
                ),
            ),
            hairline_rule(),
        ]
        .spacing(tokens::SPACE_3)
        .width(Fill);

        for acct in &self.snapshot.accounts {
            section = section
                .push(row_style(
                    acct.display_name.clone(),
                    acct.notifications_enabled,
                    self.preferences_focused(&PreferencesFocus::AccountNotifications(
                        acct.account_id.clone(),
                    )),
                    Message::SetNotificationsEnabled(
                        acct.account_id.clone(),
                        !acct.notifications_enabled,
                    ),
                ))
                .push(hairline_rule());
        }

        section.into()
    }
}
