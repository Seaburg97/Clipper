//! Hotkey settings tab — recording + blacklist management + paste shortcuts.
//!
//! --- Layout (top to bottom): ---
//! --- - Hotkey recording card (66px): label + current hotkey button ---
//! --- - Foreground app info bar (44px): icon + app name + title + paste/blacklist buttons ---
//! --- - Blacklist section: label + scrollable list box ---
//! --- - Paste shortcut section: label + scrollable list box ---

use std::rc::Rc;

use gpui::prelude::FluentBuilder;
use gpui::*;

use super::SettingsPanel;
use crate::core::i18n_keys::I18nKey;
use crate::platform::hotkey::hotkey_display;
use crate::ui::font::fs;
use crate::ui::theme::ClippiTheme;

/// Confirm action for hotkey settings operations.
/// Emitted by SettingsPanel, handled by RootView to show ConfirmDialog.
#[derive(Debug, Clone)]
pub enum HotkeyConfirmAction {
    /// Add app to hotkey blacklist.
    AddBlacklist {
        app_name: String,
    },
    /// Remove app from hotkey blacklist.
    RemoveBlacklist {
        app_name: String,
    },
    /// Add/update paste shortcut for an app.
    AddPasteShortcut {
        app_name: String,
        shortcut: String,
    },
    /// Remove paste shortcut for an app.
    RemovePasteShortcut {
        app_name: String,
    },
    AddClipboardBlacklist {
        app_name: String,
    },
    RemoveClipboardBlacklist {
        app_name: String,
    },
}

/// GPUI callback type alias for per-app list entries.
type AppCallback = Rc<dyn Fn(&mut Window, &mut App)>;

/// Optional presentation overrides for the shared recording card
/// (`render_recording_card`). `Default` reproduces the legacy rendering
/// element-for-element, so existing callers that pass `Default` keep their
/// current output unchanged (spec §5 共享组件边界).
#[derive(Clone, Copy, Default)]
struct RecordingCardOptions {
    /// Idle-state description shown in place of `HotkeyRecordingIdle`
    /// (AC-12). `None` keeps the legacy "点击开始录制" text.
    idle_desc: Option<I18nKey>,
    /// Render the clear affordance as a neutral (non-`theme.danger`) text
    /// button ("重置"/"清空") to the LEFT of the record button, shown only
    /// while recording (AC-13). `false` keeps the legacy right-side
    /// `theme.danger` red X. The clear callback semantics are unchanged in
    /// both modes.
    neutral_clear: bool,
}

impl SettingsPanel {
    /// Shared recording card: title + description + record button.
    /// Used for the main hotkey, quick hotkey and paste-plain hotkey cards.
    /// `on_clear` is an optional clear affordance shown only while recording —
    /// the idle card stays clean. `options` carries the optional AC-12/AC-13
    /// presentation overrides; passing `RecordingCardOptions::default()`
    /// renders exactly as before.
    #[allow(clippy::too_many_arguments)]
    fn render_recording_card(
        title: I18nKey,
        hotkey_display: SharedString,
        recording: bool,
        pending_single: Option<String>,
        theme: &ClippiTheme,
        on_click: impl Fn(&mut Window, &mut App) + 'static,
        on_clear: Option<AppCallback>,
        options: RecordingCardOptions,
    ) -> impl IntoElement {
        let waiting = pending_single.is_some();
        let waiting_color = rgb(0xeab308);
        // The row sits inside a settings group, so its recording state shows as
        // a background tint rather than its own card chrome.
        let row_tint = if waiting {
            rgba(0xeab30822)
        } else {
            theme.accent_soft
        };
        let recording_btn_bg = if waiting {
            rgba(0xeab30822)
        } else if recording {
            theme.accent_soft
        } else {
            theme.accent
        };
        let recording_btn_text = if waiting {
            waiting_color
        } else if recording {
            theme.accent
        } else {
            rgb(0xffffff)
        };
        let desc_color = if waiting {
            waiting_color
        } else if recording {
            theme.accent
        } else {
            theme.text_3
        };
        let desc_text = if waiting {
            I18nKey::HotkeySingleAwaiting.text()
        } else if recording {
            if cfg!(target_os = "windows") {
                I18nKey::HotkeyPressToRecordExtended.text()
            } else {
                I18nKey::HotkeyPressToRecord.text()
            }
        } else {
            // AC-12: optional idle-state description replaces the legacy
            // "点击开始录制" only when `idle_desc` is provided.
            options
                .idle_desc
                .unwrap_or(if cfg!(target_os = "windows") {
                    I18nKey::HotkeyRecordingIdleExtended
                } else {
                    I18nKey::HotkeyRecordingIdle
                })
                .text()
        };
        // Clear affordance (a text "重置" button for the paste-plain card) is
        // shown only while recording, so the idle card stays clean. It is
        // hidden during a pending single-key confirmation so it never competes
        // with the confirm affordance.
        let clear_btn = on_clear.filter(|_| recording && !waiting);

        div()
            .h(px(66.))
            .when(recording || waiting, |row| row.bg(row_tint))
            .px(px(14.))
            .flex()
            .flex_row()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    // Leave room for the recording controls and extended hints.
                    .flex_1()
                    .min_w(px(0.))
                    .mr(px(8.))
                    .child(
                        div()
                            .text_size(fs(12.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(theme.text_1)
                            .child(title.text()),
                    )
                    .child(
                        div()
                            .text_size(fs(10.))
                            .text_color(desc_color)
                            .max_w_full()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(desc_text),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    // AC-13: neutral text clear button rendered to the LEFT of
                    // the record button when `neutral_clear` is set. Clicking it
                    // still runs the exact same clear callback.
                    .when(options.neutral_clear, |row| {
                        row.when_some(clear_btn.clone(), |d, clear| {
                            let neutral = theme.text_2;
                            d.child(
                                div()
                                    .h(px(28.))
                                    .px(px(10.))
                                    .rounded(px(7.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor(CursorStyle::PointingHand)
                                    .hover(move |style| style.bg(neutral).opacity(0.15))
                                    .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        clear(window, cx);
                                    })
                                    .child(
                                        div()
                                            .text_size(fs(11.))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(neutral)
                                            .child(I18nKey::BtnReset.text()),
                                    ),
                            )
                        })
                    })
                    .child(
                        div()
                            .h(px(28.))
                            .w(px(80.))
                            .rounded(px(7.))
                            .bg(recording_btn_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .when(!recording || waiting, |d| {
                                d.cursor(CursorStyle::PointingHand)
                                    .hover(move |style| style.opacity(0.85))
                            })
                            .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                                if recording && !waiting {
                                    return;
                                }
                                on_click(window, cx);
                            })
                            .child(
                                div()
                                    .text_size(fs(11.))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(recording_btn_text)
                                    .child(if pending_single.is_some() {
                                        I18nKey::HotkeyConfirmSingle.text().to_string()
                                    } else {
                                        hotkey_display.to_string()
                                    }),
                            ),
                    )
                    // Legacy clear (X) — right of the record button, red
                    // `theme.danger` style; the default for existing callers.
                    .when(!options.neutral_clear, |row| {
                        row.when_some(clear_btn, |d, clear| {
                            let danger = theme.danger;
                            d.child(
                                div()
                                    .w(px(22.))
                                    .h(px(28.))
                                    .rounded(px(7.))
                                    .flex_shrink_0()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor(CursorStyle::PointingHand)
                                    .hover(move |style| style.bg(danger).opacity(0.15))
                                    .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        clear(window, cx);
                                    })
                                    .child(
                                        div()
                                            .font_family("iconfont")
                                            .text_size(fs(9.))
                                            .text_color(danger)
                                            .child("\u{e7b7}"),
                                    ),
                            )
                        })
                    }),
            )
    }

    pub fn render_hotkey_tab(
        &mut self,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = self.state.clone();
        let wm = self.window_manager.clone();
        let this = cx.entity().clone();

        // Snapshot current values from AppState
        let app = self.state.read(cx);
        let main_hotkey_display = hotkey_display(&app.settings.hotkey);
        let recording = app.hotkey_recording;
        let pending_single = app.pending_single_hotkey.clone();
        let blacklist = app.settings.hotkey_blacklist.clone();
        let paste_shortcuts = app.settings.paste_shortcuts.clone();
        // 「快捷粘贴纯文本」hotkey: empty = disabled (spec §2). Snapshot both
        // the value (for the display + clear affordance) and the recording flag.
        let paste_plain_hotkey = app.settings.paste_plain_hotkey.clone();
        let paste_plain_display = hotkey_display(&paste_plain_hotkey);
        let has_paste_plain_hotkey = !paste_plain_hotkey.is_empty();
        let recording_paste_plain = app.recording_paste_plain_hotkey;
        // borrow released

        // 借用本地克隆而不是 `self.theme`：下面的行构造闭包会捕获这个引用并活到函数尾部，
        // 若直接借用 `self`，后面需要 `&mut self`（`toggle_states`）的开关行就无法构造。
        let theme_owned = self.theme.clone();
        let theme = &theme_owned;

        let mut container = div().flex().flex_col().gap(px(14.)).pt(px(8.));

        // --- Global hotkeys ---
        let mut hotkey_rows: Vec<AnyElement> = vec![{
            let state = state.clone();
            let wm = wm.clone();
            let this = this.clone();

            Self::render_recording_card(
                I18nKey::HotkeyTabTitle,
                main_hotkey_display.clone().into(),
                recording,
                pending_single.clone().filter(|_| recording),
                theme,
                move |_window, cx| {
                    if state.read(cx).hotkey_recording
                        && state.read(cx).pending_single_hotkey.is_some()
                    {
                        wm.update(cx, |wm, cx| {
                            wm.confirm_pending_single_hotkey(cx);
                        });
                    } else {
                        wm.update(cx, |wm, cx| wm.start_hotkey_recording(cx));
                        state.update(cx, |s, _cx| s.hotkey_recording = true);
                    }
                    this.update(cx, |_panel, cx| cx.notify());
                },
                None,
                RecordingCardOptions::default(),
            )
            .into_any_element()
        }
        .into_any_element()];
        hotkey_rows.push({
            let state = state.clone();
            let wm = wm.clone();
            let this = this.clone();
            let app = state.read(cx);
            let recording_quick = app.recording_quick_hotkey;
            Self::render_recording_card(
                I18nKey::QuickHotkeyLabel,
                hotkey_display(&app.settings.quick_hotkey).into(),
                recording_quick,
                pending_single.clone().filter(|_| recording_quick),
                theme,
                move |_, cx| {
                    if state.read(cx).recording_quick_hotkey
                        && state.read(cx).pending_single_hotkey.is_some()
                    {
                        wm.update(cx, |wm, cx| {
                            wm.confirm_pending_single_hotkey(cx);
                        });
                    } else {
                        wm.update(cx, |wm, cx| wm.start_hotkey_recording(cx));
                        state.update(cx, |s, _| s.recording_quick_hotkey = true);
                    }
                    this.update(cx, |_, cx| cx.notify());
                },
                None,
                RecordingCardOptions::default(),
            )
            .into_any_element()
        });
        hotkey_rows.push(
            {
                let state = state.clone();
                let wm = wm.clone();
                let this = this.clone();
                let theme = theme.clone();
                // Empty state display mirrors the has_hotkey empty style
                // (muted "点击录制" label instead of a blank button).
                let display: SharedString = if has_paste_plain_hotkey {
                    paste_plain_display.clone().into()
                } else {
                    I18nKey::HotkeyClickRecord.text().into()
                };
                let clear_cb: Option<AppCallback> = has_paste_plain_hotkey.then(|| {
                    let wm = wm.clone();
                    let this = this.clone();
                    let cb: AppCallback = Rc::new(move |_window, cx| {
                        wm.update(cx, |wm, cx| wm.clear_paste_plain_hotkey(cx));
                        this.update(cx, |_panel, cx| cx.notify());
                    });
                    cb
                });
                Self::render_recording_card(
                    I18nKey::HotkeyPastePlainLabel,
                    display,
                    recording_paste_plain,
                    pending_single.clone().filter(|_| recording_paste_plain),
                    &theme,
                    move |_window, cx| {
                        if state.read(cx).recording_paste_plain_hotkey
                            && state.read(cx).pending_single_hotkey.is_some()
                        {
                            wm.update(cx, |wm, cx| wm.confirm_pending_single_hotkey(cx));
                        } else {
                            state.update(cx, |s, _cx| s.recording_paste_plain_hotkey = true);
                            wm.update(cx, |wm, cx| wm.start_paste_plain_hotkey_recording(cx));
                        }
                        this.update(cx, |_panel, cx| cx.notify());
                    },
                    clear_cb,
                    RecordingCardOptions {
                        idle_desc: Some(I18nKey::HotkeyPastePlainDesc),
                        neutral_clear: true,
                    },
                )
            }
            .into_any_element(),
        );
        for (id, label, value) in [
            (
                crate::platform::hotkey::FILE_STATION_HOTKEY_ID,
                I18nKey::FileStationHotkey,
                self.state.read(cx).settings.file_station_hotkey.clone(),
            ),
            (
                crate::platform::hotkey::CONTINUOUS_PASTE_HOTKEY_ID,
                I18nKey::ContinuousPasteHotkey,
                self.state.read(cx).settings.continuous_paste_hotkey.clone(),
            ),
        ] {
            let station_recording = wm.read(cx).is_recording_builtin(id);
            let display = hotkey_display(&value);
            let pending = self
                .state
                .read(cx)
                .pending_single_hotkey
                .clone()
                .filter(|_| station_recording);
            let manager = wm.clone();
            let clear_manager = wm.clone();
            hotkey_rows.push(
                Self::render_recording_card(
                    label,
                    if display.is_empty() {
                        "点击录制".into()
                    } else {
                        display.into()
                    },
                    station_recording,
                    pending,
                    &theme,
                    move |_, cx| {
                        manager.update(cx, |wm, cx| {
                            if wm.is_recording_builtin(id) && wm.confirm_pending_single_hotkey(cx) {
                                return;
                            }
                            wm.start_item_hotkey_recording(id, String::new(), cx);
                        });
                    },
                    Some(Rc::new(move |_, cx| {
                        clear_manager.update(cx, |wm, cx| wm.clear_builtin_hotkey(id, cx));
                    })),
                    RecordingCardOptions::default(),
                )
                .into_any_element(),
            );
        }

        // Keep the interception control beside each configured binding.
        let settings = &self.state.read(cx).settings;
        let values = vec![settings.hotkey.clone(), settings.quick_hotkey.clone(),
            settings.paste_plain_hotkey.clone(), settings.file_station_hotkey.clone(),
            settings.continuous_paste_hotkey.clone()];
        let mut configured_rows: Vec<(AnyElement, String)> = hotkey_rows.into_iter().zip(values).collect();
        for (id, value) in self.state.read(cx).db.get_all_custom_item_hotkeys().unwrap_or_default() {
            configured_rows.push((div().flex_1().px(px(14.)).text_size(fs(12.))
                .child(format!("条目 {id}（动作参数：item={id}） · {}", hotkey_display(&value))).into_any_element(), value));
        }
        hotkey_rows = configured_rows.into_iter().enumerate().map(|(index, (row, value))| {
            let enabled = self.state.read(cx).settings.priority_hotkeys.contains(&value);
            let state = state.clone();
            let manager = wm.clone();
            let panel = this.clone();
            let available = !value.is_empty() && cfg!(target_os = "windows");
            div().flex().items_center().child(div().flex_1().min_w(px(0.)).child(row))
                .child(div().id(("priority-hotkey", index)).mr(px(14.)).text_size(fs(11.))
                    .text_color(if enabled { theme.accent } else { theme.text_3 })
                    .opacity(if available { 1. } else { 0.4 })
                    .cursor(CursorStyle::PointingHand)
                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                        cx.stop_propagation();
                        if !available { return; }
                        state.update(cx, |app, _| {
                            let priorities = &mut app.settings.priority_hotkeys;
                            if priorities.contains(&value) { priorities.retain(|entry| entry != &value); }
                            else { priorities.push(value.clone()); }
                            app.settings.save();
                        });
                        manager.update(cx, |wm, cx| wm.reload_priority_hotkeys(cx));
                        panel.update(cx, |_, cx| cx.notify());
                    })
                    .child(if enabled { "☑ 优先拦截" } else { "☐ 优先拦截" }))
                .into_any_element()
        }).collect();
        container = container.child(self.settings_group(I18nKey::GroupHotkeys.text(), hotkey_rows));

        // --- Lists & exclusions ---
        let mut list_rows: Vec<AnyElement> = vec![{
            let this_click = this.clone();
            let count = blacklist.len();
            let desc = I18nKey::ClipboardAppBlacklistCount.fmt(&[&count.to_string()]);
            self.setting_row_opener(
                I18nKey::HotkeyBlacklist.text(),
                &desc,
                move |_window, cx| {
                    this_click.update(cx, |panel, cx| {
                        panel.toggle_hotkey_blacklist_popup();
                        cx.notify();
                    });
                },
            )
        }
        .into_any_element()];
        if cfg!(target_os = "windows") {
            let build_paste_shortcuts = |root: Div| {
                let count = paste_shortcuts.len();
                let desc = I18nKey::ClipboardAppBlacklistCount.fmt(&[&count.to_string()]);
                let this_click = this.clone();
                root.child(self.setting_row_opener(
                    I18nKey::HotkeyPasteShortcut.text(),
                    &desc,
                    move |_window, cx| {
                        this_click.update(cx, |panel, cx| {
                            panel.toggle_paste_shortcuts_popup();
                            cx.notify();
                        });
                    },
                ))
            };
            list_rows.push(build_paste_shortcuts(div()).into_any_element());
        }
        container =
            container.child(self.settings_group(I18nKey::GroupHotkeyLists.text(), list_rows));

        container
    }
}
