//! General settings tab — language, startup, theme, position.
//!

use gpui::*;
#[cfg(target_os = "windows")]
use gpui_component::input::Input;

use crate::core;
use crate::core::frontend::PositionMode;
use crate::core::i18n_keys::I18nKey;
use crate::core::settings::{set_auto_start, AutoStartChange};
use crate::ui::components::slider::SliderDetent;
use crate::ui::settings::SettingsEvent;

use super::SettingsPanel;

impl SettingsPanel {
    #[cfg(target_os = "windows")]
    fn save_favorites_quicker_action(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = self.favorites_quicker_action_input.read(cx).value();
        let action_id = match input.trim() {
            "" => core::settings::default_favorites_quicker_action_id(),
            value => match uuid::Uuid::parse_str(value) {
                Ok(id) => id.to_string(),
                Err(_) => {
                    self.state.update(cx, |state, cx| {
                        state.show_warning_toast(I18nKey::InvalidFavoritesQuickerActionId.text());
                        cx.notify();
                    });
                    return;
                }
            },
        };
        let saved = self.state.update(cx, |state, cx| {
            let mut settings = state.settings.clone();
            settings.favorites_quicker_action_id = action_id.clone();
            let saved = match settings.save_result() {
                Ok(()) => {
                    state.settings = settings;
                    state.show_toast(I18nKey::SavedFavoritesQuickerActionId.text());
                    true
                }
                Err(error) => {
                    log::error!("Failed to save Quicker action ID: {error}");
                    state.show_warning_toast(I18nKey::EditSaveFailed.text());
                    false
                }
            };
            cx.notify();
            saved
        });
        if saved {
            self.favorites_quicker_action_input.update(cx, |input, cx| {
                input.set_value(&action_id, window, cx);
            });
        }
    }

    pub fn render_general_tab(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = self.state.clone();
        let wm = self.window_manager.clone();
        let this = cx.entity().clone();

        // --- Snapshot current values from AppState ---
        let app = self.state.read(cx);
        let auto_start = app.settings.auto_start;
        #[cfg(target_os = "windows")]
        let admin_paste_mode = core::settings::admin_paste_mode();
        let auto_hide = app.settings.auto_hide;
        let silent_start = app.settings.silent_start;
        let always_reset = app.settings.always_reset_to_clipboard;
        let hide_tray_icon = app.settings.hide_tray_icon;
        #[cfg(target_os = "windows")]
        let block_system_behaviors = app.settings.block_system_window_behaviors;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        let hide_taskbar_icon = app.settings.hide_taskbar_icon;
        let theme_str = app.settings.theme.clone();
        let theme_color = app.settings.theme_color.clone();
        let position_mode = app.settings.window_position_mode.clone();

        let font_size_level = app.settings.font_size_level.clone();
        let font_size_scale = app
            .settings
            .font_size_scale
            .unwrap_or_else(|| crate::ui::font::level_scale(&font_size_level));
        let font_family = app.settings.font_family.clone();
        // --- borrow released here — `app` is a &AppState reference ---

        // --- Derive display indices from string settings ---
        let theme_idx = match theme_str.as_str() {
            "dark" => 1,
            "light" => 2,
            _ => 0,
        };
        let position_idx = match position_mode.as_str() {
            "follow" => 1,
            "remember" => 2,
            _ => 0,
        };
        let mut container = div().flex().flex_col().gap(px(14.)).pt(px(8.));
        // --- Startup ---
        // Elevated builds auto-start through a logon task (a `Run` value cannot
        // elevate at logon), so the row says which mechanism is in use.
        let auto_start_desc_on = if auto_start
            && core::settings::auto_start_method() == core::settings::AutoStartMethod::ElevatedTask
        {
            I18nKey::DescAutoStartTask
        } else {
            I18nKey::DescAutoStart
        };
        let startup_rows: Vec<AnyElement> = vec![
            self.render_toggle_row(
                I18nKey::SettingAutoStart,
                auto_start_desc_on,
                I18nKey::DescAutoStart,
                auto_start,
                window,
                cx,
                |state, _this, _window, _cx| {
                    let new_val = !state.read(_cx).settings.auto_start;
                    let outcome = match set_auto_start(new_val) {
                        Ok(outcome) => outcome,
                        Err(e) => {
                            log::error!("Failed to set auto-start: {e}");
                            state.update(_cx, |s, _cx| {
                                s.show_warning_toast(I18nKey::ToastAutoStartFailed.text());
                            });
                            return;
                        }
                    };
                    state.update(_cx, |s, _cx| {
                        s.settings.auto_start = new_val;
                        s.settings.save();
                        // The elevated logon task is the only registration that
                        // works for an elevated build, so report both when it
                        // failed and when a leftover task could not be cleared.
                        match outcome {
                            AutoStartChange::Applied => {}
                            #[cfg(target_os = "windows")]
                            AutoStartChange::AppliedWithoutElevation => {
                                s.show_warning_toast(I18nKey::ToastAutoStartWithoutElevation.text())
                            }
                            #[cfg(target_os = "windows")]
                            AutoStartChange::KeptElevatedTask => {
                                s.show_warning_toast(I18nKey::ToastAutoStartKeptElevatedTask.text())
                            }
                            #[cfg(target_os = "windows")]
                            AutoStartChange::LeftoverElevatedTask => {
                                s.show_warning_toast(I18nKey::ToastAutoStartLeftoverTask.text())
                            }
                        }
                    });
                },
            )
            .into_any_element(),
            self.render_toggle_row(
                I18nKey::SettingSilentStart,
                I18nKey::DescSilentStart,
                I18nKey::DescSilentStart,
                silent_start,
                window,
                cx,
                |state, _this, _window, _cx| {
                    state.update(_cx, |s, _cx| {
                        s.settings.silent_start = !s.settings.silent_start;
                        s.settings.save();
                    });
                },
            )
            .into_any_element(),
        ];
        #[cfg(target_os = "windows")]
        let mut startup_rows = startup_rows;
        #[cfg(target_os = "windows")]
        startup_rows.insert(
            1,
            self.render_toggle_row(
                I18nKey::SettingAdminPasteMode,
                I18nKey::DescAdminPasteModeOn,
                I18nKey::DescAdminPasteModeOff,
                admin_paste_mode,
                window,
                cx,
                |state, _this, _window, _cx| {
                    let enable = !core::settings::admin_paste_mode();
                    if let Err(e) = core::settings::set_admin_paste_mode(enable) {
                        log::error!("Failed to change administrator paste mode: {e}");
                        state.update(_cx, |s, _cx| {
                            s.show_warning_toast(I18nKey::ToastAdminPasteModeFailed.text());
                        });
                        return;
                    }

                    // An elevated executable cannot auto-start through the Run
                    // key. Keep the registration in sync with the new mode.
                    let auto_start = state.read(_cx).settings.auto_start;
                    let auto_start_outcome = set_auto_start(auto_start);
                    // Turning the mode off must not leave an elevated logon
                    // task behind, or it would still launch Clippi elevated.
                    if !enable
                        && matches!(
                            &auto_start_outcome,
                            Ok(AutoStartChange::KeptElevatedTask)
                                | Ok(AutoStartChange::LeftoverElevatedTask)
                                | Err(_)
                        )
                    {
                        if let Err(e) = core::settings::set_admin_paste_mode(true) {
                            log::error!(
                                "Failed to restore administrator mode after auto-start error: {e}"
                            );
                        }
                    }
                    state.update(_cx, |s, _cx| {
                        if matches!(&auto_start_outcome, Ok(AutoStartChange::Applied)) {
                            s.show_toast(I18nKey::ToastAdminPasteModeChanged.text());
                            return;
                        }
                        match auto_start_outcome {
                            Ok(AutoStartChange::Applied) => {}
                            Ok(AutoStartChange::AppliedWithoutElevation) => s.show_warning_toast(
                                I18nKey::ToastAdminPasteNeedsElevatedRestart.text(),
                            ),
                            Ok(AutoStartChange::KeptElevatedTask) => {
                                s.show_warning_toast(I18nKey::ToastAutoStartKeptElevatedTask.text())
                            }
                            Ok(AutoStartChange::LeftoverElevatedTask) => {
                                s.show_warning_toast(I18nKey::ToastAutoStartLeftoverTask.text())
                            }
                            Err(ref e) => {
                                log::error!(
                                    "Failed to update auto-start after admin mode change: {e}"
                                );
                                s.show_warning_toast(I18nKey::ToastAutoStartFailed.text());
                            }
                        }
                    });
                },
            )
            .into_any_element(),
        );
        container =
            container.child(self.settings_group(I18nKey::GroupStartup.text(), startup_rows));

        // --- Window behaviour ---
        let mut window_rows: Vec<AnyElement> = vec![
            {
                let wm = wm.clone();
                self.render_toggle_row(
                    I18nKey::SettingAutoHide,
                    I18nKey::DescAutoHide,
                    I18nKey::DescAutoHide,
                    auto_hide,
                    window,
                    cx,
                    move |state, _this, _window, _cx| {
                        let new_val = state.update(_cx, |s, _cx| {
                            s.settings.auto_hide = !s.settings.auto_hide;
                            s.settings.save();
                            s.settings.auto_hide
                        });
                        wm.update(_cx, |wm, _cx| wm.set_auto_hide(new_val));
                    },
                )
            }
            .into_any_element(),
            self.render_toggle_row(
                I18nKey::SettingAlwaysResetToClipboard,
                I18nKey::DescAlwaysResetToClipboard,
                I18nKey::DescAlwaysResetToClipboardOff,
                always_reset,
                window,
                cx,
                |state, _this, _window, _cx| {
                    state.update(_cx, |s, _cx| {
                        s.settings.always_reset_to_clipboard =
                            !s.settings.always_reset_to_clipboard;
                        s.settings.save();
                    });
                },
            )
            .into_any_element(),
        ];
        window_rows.push({
            let wm = wm.clone();
            self.render_toggle_row(
                I18nKey::SettingHideTray,
                I18nKey::DescHideTray,
                I18nKey::DescHideTray,
                hide_tray_icon,
                window,
                cx,
                move |state, _, _, cx| {
                    let hide = state.update(cx, |state, cx| {
                        state.settings.hide_tray_icon = !state.settings.hide_tray_icon;
                        state.settings.save();
                        cx.notify();
                        state.settings.hide_tray_icon
                    });
                    wm.update(cx, |wm, _| wm.set_hide_tray_icon(hide));
                },
            )
            .into_any_element()
        });
        #[cfg(target_os = "windows")]
        window_rows.push(
            {
                let wm = wm.clone();
                self.render_toggle_row(
                    I18nKey::SettingHideTaskbar,
                    I18nKey::DescHideTaskbar,
                    I18nKey::DescHideTaskbar,
                    hide_taskbar_icon,
                    window,
                    cx,
                    move |state, _this, _window, _cx| {
                        let new_val = state.update(_cx, |s, _cx| {
                            s.settings.hide_taskbar_icon = !s.settings.hide_taskbar_icon;
                            s.settings.save();
                            s.settings.hide_taskbar_icon
                        });
                        wm.update(_cx, |wm, cx| wm.set_hide_taskbar_icon(new_val, cx));
                    },
                )
            }
            .into_any_element(),
        );
        #[cfg(target_os = "macos")]
        window_rows.push(
            {
                let wm = wm.clone();
                self.render_toggle_row(
                    I18nKey::SettingHideDockIcon,
                    I18nKey::DescHideDockIcon,
                    I18nKey::DescHideDockIcon,
                    hide_taskbar_icon,
                    window,
                    cx,
                    move |state, _this, _window, _cx| {
                        let hide_dock_icon = state.update(_cx, |s, _cx| {
                            s.settings.hide_taskbar_icon = !s.settings.hide_taskbar_icon;
                            s.settings.save();
                            s.settings.hide_taskbar_icon
                        });
                        wm.update(_cx, |wm, cx| wm.set_hide_taskbar_icon(hide_dock_icon, cx));
                    },
                )
            }
            .into_any_element(),
        );
        #[cfg(target_os = "windows")]
        window_rows.push(
            {
                let wm = wm.clone();
                self.render_toggle_row(
                    I18nKey::SettingBlockSysBehavior,
                    I18nKey::DescBlockSysBehavior,
                    I18nKey::DescBlockSysBehavior,
                    block_system_behaviors,
                    window,
                    cx,
                    move |state, _this, _window, _cx| {
                        let new_val = state.update(_cx, |s, _cx| {
                            s.settings.block_system_window_behaviors =
                                !s.settings.block_system_window_behaviors;
                            s.settings.save();
                            s.settings.block_system_window_behaviors
                        });
                        wm.update(_cx, |wm, cx| {
                            wm.set_block_system_window_behaviors(new_val, cx)
                        });
                    },
                )
            }
            .into_any_element(),
        );
        let ball_enabled = self.state.read(cx).settings.file_station_ball;
        window_rows.push(
            self.render_toggle_row(
                I18nKey::FileStationBall,
                I18nKey::FileStationBallDesc,
                I18nKey::FileStationBallDesc,
                ball_enabled,
                window,
                cx,
                |state, _, _, cx| {
                    state.update(cx, |state, cx| {
                        state.settings.file_station_ball = !state.settings.file_station_ball;
                        state.settings.save();
                        cx.notify();
                    });
                },
            )
            .into_any_element(),
        );
        {
            let state = self.state.clone();
            let this = this.clone();
            let sizes = [56.0_f32, 64.0, 76.0, 88.0, 100.0];
            let labels = ["56", "64", "76", "88", "100"];
            let detents = labels
                .iter()
                .map(|label| SliderDetent::major(*label))
                .collect();
            let current = self.state.read(cx).settings.file_station_ball_size;
            let active = sizes
                .iter()
                .position(|size| (*size - current).abs() < 0.5)
                .unwrap_or(2);
            window_rows.push(
                self.setting_row_with_slider(
                    "悬浮球大小",
                    "固定像素大小，不随显示器缩放变化",
                    detents,
                    active,
                    "file-station-ball-size",
                    move |index, _window, _cx| {
                        let size = sizes[index.min(sizes.len() - 1)];
                        state.update(_cx, |state, _cx| {
                            state.settings.file_station_ball_size = size;
                            state.settings.save();
                        });
                        this.update(_cx, |_panel, cx| cx.notify());
                    },
                    move |_window, _cx| {},
                )
                .into_any_element(),
            );
        }
        let quick_rows: Vec<AnyElement> = vec![{
            let wm = wm.clone();
            let quick_enabled = self.state.read(cx).settings.quick_hotkey_enabled;
            self.render_toggle_row(
                I18nKey::SettingQuickWindow,
                I18nKey::DescQuickWindow,
                I18nKey::DescQuickWindow,
                quick_enabled,
                window,
                cx,
                move |state, _this, _window, _cx| {
                    let new_val = !state.read(_cx).settings.quick_hotkey_enabled;
                    state.update(_cx, |s, _cx| {
                        s.settings.quick_hotkey_enabled = new_val;
                        if new_val && s.settings.quick_hotkey == s.settings.hotkey {
                            s.settings.quick_hotkey = "Alt+Shift+F11".to_string();
                        }
                        s.settings.save();
                    });
                    wm.update(_cx, |wm, cx| {
                        if new_val {
                            wm.reload_quick_hotkey(cx);
                        } else {
                            wm.disable_quick_hotkey();
                        }
                    });
                },
            )
        }
        .into_any_element()];

        container = container.child(self.settings_group(I18nKey::GroupWindow.text(), window_rows));

        // --- Quick paste window ---
        #[cfg(target_os = "windows")]
        let quick_rows = {
            let mut rows = quick_rows;
            rows.push(
                self.row_shell()
                    .child(self.row_text(
                        I18nKey::SettingFavoritesQuickerActionId.text(),
                        I18nKey::DescFavoritesQuickerActionId.text(),
                    ))
                    .child(
                        div()
                            .w(px(250.))
                            .child(Input::new(&self.favorites_quicker_action_input).w_full())
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                                if event.keystroke.key == "enter" {
                                    cx.stop_propagation();
                                    this.save_favorites_quicker_action(window, cx);
                                }
                            })),
                    )
                    .child(
                        div()
                            .id("save-favorites-quicker-action")
                            .px(px(10.))
                            .py(px(5.))
                            .rounded(px(6.))
                            .border(px(1.))
                            .border_color(self.theme.divider)
                            .text_color(self.theme.text_1)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save_favorites_quicker_action(window, cx);
                            }))
                            .child(I18nKey::EditSave.text()),
                    )
                    .into_any_element(),
            );
            rows
        };
        container =
            container.child(self.settings_group(I18nKey::GroupQuickWindow.text(), quick_rows));

        // --- Appearance ---
        let appearance_rows: Vec<AnyElement> = vec![
            {
                let state = state.clone();
                let this = this.clone();
                self.setting_row_with_options(
                    I18nKey::SettingTheme.text(),
                    I18nKey::DescTheme.text(),
                    &[
                        ("system", I18nKey::ThemeSystem.text()),
                        ("dark", I18nKey::ThemeDark.text()),
                        ("light", I18nKey::ThemeLight.text()),
                    ],
                    match theme_idx {
                        1 => "dark",
                        2 => "light",
                        _ => "system",
                    },
                    move |key, _window, _cx| {
                        let theme_str = key.to_string();
                        state.update(_cx, |s, _cx| {
                            s.settings.theme = theme_str.clone();
                            s.settings.save();
                        });
                        this.update(_cx, |_panel, cx| {
                            cx.emit(SettingsEvent::ThemeChanged);
                            cx.notify();
                        });
                    },
                )
            }
            .into_any_element(),
            {
                let state = state.clone();
                let this = this.clone();
                self.setting_row_with_options(
                    I18nKey::SettingThemeColor.text(),
                    I18nKey::DescThemeColor.text(),
                    &[
                        ("default", I18nKey::ThemeColorDefault.text()),
                        ("system", I18nKey::ThemeColorSystem.text()),
                    ],
                    if theme_color == "system" {
                        "system"
                    } else {
                        "default"
                    },
                    move |key, _window, cx| {
                        state.update(cx, |s, cx| {
                            s.settings.theme_color = key.to_string();
                            s.settings.save();
                            cx.notify();
                        });
                        this.update(cx, |_, cx| {
                            cx.emit(SettingsEvent::ThemeChanged);
                            cx.notify();
                        });
                    },
                )
            }
            .into_any_element(),
            {
                let this = this.clone();
                let display = if font_family.is_empty() {
                    I18nKey::FontFamilySystem.text().to_string()
                } else {
                    font_family.clone()
                };
                self.setting_row_with_value(
                    I18nKey::SettingFontFamily.text(),
                    I18nKey::DescFontFamily.text(),
                    display,
                    move |_window, _cx| {
                        this.update(_cx, |panel, cx| {
                            panel.open_font_picker(cx);
                        });
                    },
                )
            }
            .into_any_element(),
            {
                let state = state.clone();
                let this = this.clone();
                let this_preview = this.clone();
                // 4 labelled major detents with an unlabelled minor stop between
                // each pair, so the size can be nudged in finer increments.
                let major_labels = [
                    I18nKey::FontSizeCompact.text(),
                    I18nKey::FontSizeStandard.text(),
                    I18nKey::FontSizeLarge.text(),
                    I18nKey::FontSizeXLarge.text(),
                ];
                let detents: Vec<SliderDetent> = (0..crate::ui::font::FONT_SIZE_DETENTS.len())
                    .map(|i| {
                        match crate::ui::font::FONT_SIZE_MAJOR_DETENTS
                            .iter()
                            .position(|major| *major == i)
                        {
                            Some(pos) => SliderDetent::major(major_labels[pos]),
                            None => SliderDetent::minor(),
                        }
                    })
                    .collect();
                let active = crate::ui::font::detent_for_scale(font_size_scale);
                self.setting_row_with_slider(
                    I18nKey::SettingFontSize.text(),
                    I18nKey::DescFontSize.text(),
                    detents,
                    active,
                    "font-size-slider",
                    move |index, _window, _cx| {
                        let scale = crate::ui::font::FONT_SIZE_DETENTS
                            [index.min(crate::ui::font::FONT_SIZE_DETENTS.len() - 1)];
                        state.update(_cx, |s, _cx| {
                            s.settings.font_size_scale = Some(scale);
                            s.settings.save();
                        });
                        crate::ui::font::apply_scale(scale);
                        crate::ui::font::apply_to_global_theme(_cx);
                        this.update(_cx, |_panel, cx| {
                            cx.emit(SettingsEvent::FontChanged);
                            cx.notify();
                        });
                    },
                    move |_window, _cx| {
                        // Visual-only: repaint so the knob follows the pointer.
                        this_preview.update(_cx, |_panel, cx| cx.notify());
                    },
                )
            }
            .into_any_element(),
        ];
        container =
            container.child(self.settings_group(I18nKey::GroupAppearance.text(), appearance_rows));

        // --- Window position ---
        let position_rows: Vec<AnyElement> = vec![{
            let state = state.clone();
            let wm = wm.clone();
            let this = this.clone();
            self.setting_row_with_options(
                I18nKey::SettingPosition.text(),
                I18nKey::DescPosition.text(),
                &[
                    ("center", I18nKey::PosCenter.text()),
                    ("follow", I18nKey::PosFollow.text()),
                    ("remember", I18nKey::PosRemember.text()),
                ],
                match position_idx {
                    1 => "follow",
                    2 => "remember",
                    _ => "center",
                },
                move |key, _window, _cx| {
                    let mode = PositionMode::from_str(key);
                    state.update(_cx, |s, _cx| {
                        s.settings.window_position_mode = key.to_string();
                        s.settings.save();
                    });
                    wm.update(_cx, |wm, _cx| wm.set_position_mode(mode));
                    this.update(_cx, |_panel, cx| cx.notify());
                },
            )
        }
        .into_any_element()];
        container =
            container.child(self.settings_group(I18nKey::GroupPosition.text(), position_rows));

        container
    }
}
