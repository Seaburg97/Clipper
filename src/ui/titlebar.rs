//! Compact window chrome with animated shortcut hints.

use crate::ui::font::fs;
use gpui::prelude::*;
use gpui::*;
use gpui_component::tooltip::Tooltip;
use std::sync::{Arc, OnceLock};

use crate::core::i18n_keys::I18nKey;
use crate::state::app::AppState;

use super::clipboard_list::ClipboardListView;
use super::theme::ClippiTheme;

const TITLEBAR_BUTTON_SIZE: f32 = 28.0;

/// Shared hit area and hover treatment for every titlebar action.
fn titlebar_button(id: &'static str, theme: &ClippiTheme) -> Stateful<Div> {
    div()
        .id(id)
        .size(px(TITLEBAR_BUTTON_SIZE))
        .rounded(px(6.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(|style| style.bg(theme.btn_hover))
}

pub(crate) fn titlebar_logo_image() -> Arc<Image> {
    static LOGO: OnceLock<Arc<Image>> = OnceLock::new();
    LOGO.get_or_init(|| {
        Arc::new(Image::from_bytes(
            ImageFormat::Png,
            include_bytes!("../../assets/LOGO_notext.png").to_vec(),
        ))
    })
    .clone()
}

pub enum TitlebarEvent {
    TogglePin,
    ToggleTransfer,
    OpenFavorites,
    OpenSettings,
}

pub struct Titlebar {
    state: Entity<AppState>,
    list_view: Entity<ClipboardListView>,
    pinned: bool,

    theme: ClippiTheme,
}

impl Titlebar {
    pub fn new(
        state: Entity<AppState>,
        list_view: Entity<ClipboardListView>,
        theme: ClippiTheme,
    ) -> Self {
        Self {
            state,
            list_view,
            pinned: false,

            theme,
        }
    }

    pub fn set_pinned(&mut self, pinned: bool, cx: &mut Context<Self>) {
        self.pinned = pinned;
        cx.notify();
    }

    pub fn set_theme(&mut self, theme: ClippiTheme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }
}

impl EventEmitter<TitlebarEvent> for Titlebar {}

impl Render for Titlebar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let (hotkeys_active, show_hotkeys_filter) = {
            let state = self.state.read(cx);
            let active = state.filters.is_hotkeys_active();
            (active, active || state.has_hotkey_items)
        };
        let (transfer_active, show_transfer_filter) = {
            let state = self.state.read(cx);
            (state.file_station_visible, true)
        };
        let pinned = self.pinned;
        let accent = theme.accent;
        let text_2 = theme.text_2;
        let hotkey_state = self.state.clone();
        let hotkey_list_view = self.list_view.clone();
        let transfer_titlebar = cx.entity().clone();
        let favorites_titlebar = cx.entity().clone();
        let hotkey_titlebar = cx.entity().clone();
        let pin_titlebar = cx.entity().clone();
        let settings_titlebar = cx.entity().clone();
        let logo = titlebar_logo_image();
        // DWM clips the rounded window on Windows, so the bar must stay square
        // or its own arc would show inside the system corner.
        let top_radius = if crate::core::frontend::SYSTEM_DRAWN_FRAME {
            0.
        } else {
            crate::core::frontend::PANEL_RADIUS
        };

        div()
            .flex()
            .flex_row()
            .items_center()
            .w_full()
            .h(px(30.0))
            .flex_shrink_0()
            .rounded_t(px(top_radius))
            .bg(theme.titlebar_bg)
            // --- Left: logo + app name (also serves as drag area) ---
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .pl(px(12.))
                    .pr(px(4.))
                    .gap(px(7.))
                    .window_control_area(WindowControlArea::Drag)
                    // --- Logo (20x20, loaded from assets) ---
                    .child(gpui::img(logo).w(px(20.)).h(px(20.)))
                    // --- App name ---
                    .child(
                        div()
                            .text_size(fs(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(text_2)
                            .child(I18nKey::TitlebarAppName.text()),
                    ),
            )
            // --- Spacer ---
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .window_control_area(WindowControlArea::Drag),
            )
            // --- Right: icon buttons ---
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.))
                    .pr(px(4.))
                    // --- Custom hotkey filter button (28x28) ---
                    .when(show_hotkeys_filter, |bar| {
                        bar.child(
                            div().relative().child(
                                titlebar_button("titlebar-hotkeys-filter", theme)
                                    .tooltip(|window, cx| {
                                        let label = I18nKey::TitlebarTooltipHotkeys.text();
                                        Tooltip::element(move |_window, _cx| {
                                            div().text_size(fs(10.)).child(label)
                                        })
                                        .build(window, cx)
                                    })
                                    .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                                        let items = hotkey_state.update(cx, |state, _cx| {
                                            state.toggle_hotkeys_filter();
                                            state.visible_items()
                                        });
                                        hotkey_list_view
                                            .update(cx, |list, cx| list.set_items(items, cx));
                                        hotkey_titlebar.update(cx, |_titlebar, cx| cx.notify());
                                    })
                                    .child(
                                        div()
                                            .text_size(fs(15.))
                                            .font_family("iconfont")
                                            .text_color(if hotkeys_active {
                                                accent
                                            } else {
                                                text_2
                                            })
                                            .child("\u{e66b}"),
                                    ),
                            ),
                        )
                    })
                    // --- Transfer station filter button (28x28) ---
                    .when(show_transfer_filter, |bar| {
                        bar.child(
                            div().relative().child(
                                titlebar_button("titlebar-transfer-filter", theme)
                                    .tooltip(|window, cx| {
                                        let label = I18nKey::TransferStation.text();
                                        Tooltip::element(move |_window, _cx| {
                                            div().text_size(fs(10.)).child(label)
                                        })
                                        .build(window, cx)
                                    })
                                    .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                                        transfer_titlebar.update(cx, |_titlebar, cx| {
                                            cx.emit(TitlebarEvent::ToggleTransfer);
                                        });
                                    })
                                    .child(
                                        div()
                                            .text_size(fs(15.))
                                            .font_family("iconfont")
                                            .text_color(if transfer_active {
                                                accent
                                            } else {
                                                text_2
                                            })
                                            .child("\u{e794}"),
                                    ),
                            ),
                        )
                    })
                    .child(
                        titlebar_button("titlebar-favorites", theme)
                            .tooltip(|window, cx| {
                                Tooltip::element(|_, _| {
                                    div().text_size(fs(10.)).child("收藏面板")
                                })
                                .build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                favorites_titlebar.update(cx, |_, cx| {
                                    cx.emit(TitlebarEvent::OpenFavorites);
                                });
                            })
                            .child(
                                div()
                                    .text_size(fs(15.))
                                    .font_family("iconfont")
                                    .text_color(text_2)
                                    .child("\u{e68d}"),
                            ),
                    )
                    // --- Pin button (28x28) ---
                    .child(
                        titlebar_button("titlebar-pin", theme)
                            .tooltip(move |window, cx| {
                                let label = if pinned {
                                    I18nKey::TitlebarTooltipUnpin.text()
                                } else {
                                    I18nKey::TitlebarTooltipPin.text()
                                };
                                Tooltip::element(move |_window, _cx| {
                                    div().text_size(fs(10.)).child(label)
                                })
                                .build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                                pin_titlebar.update(cx, |_titlebar, cx| {
                                    cx.emit(TitlebarEvent::TogglePin);
                                });
                            })
                            .child(
                                div()
                                    .text_size(fs(15.))
                                    .font_family("iconfont")
                                    .text_color(if pinned { accent } else { text_2 })
                                    .child("\u{e633}"),
                            ),
                    )
                    // --- Settings button (28x28) ---
                    .child(
                        titlebar_button("titlebar-settings", theme)
                            .tooltip(|window, cx| {
                                Tooltip::element(|_, _| {
                                    div()
                                        .text_size(fs(10.))
                                        .child(I18nKey::SettingsTitle.text())
                                })
                                .build(window, cx)
                            })
                            .on_mouse_down(MouseButton::Left, move |_ev, _window, cx| {
                                settings_titlebar.update(cx, |_titlebar, cx| {
                                    cx.emit(TitlebarEvent::OpenSettings);
                                });
                            })
                            .child(
                                div()
                                    .text_size(fs(16.))
                                    .font_family("iconfont")
                                    .text_color(text_2)
                                    .child("\u{e6b6}"),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::titlebar_logo_image;

    #[test]
    fn titlebar_logo_is_embedded_and_decodable() {
        let logo = titlebar_logo_image();
        assert_eq!(logo.format, gpui::ImageFormat::Png);
        assert!(image::load_from_memory(&logo.bytes).is_ok());
    }
}
