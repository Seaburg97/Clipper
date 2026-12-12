//! Focusable editors reused by the otherwise non-activating favorites panel.
use super::{
    edit_panel::{EditPanel, EditPanelEvent},
    font::fs,
    quick_paste::QuickPasteView,
    theme::ClippiTheme,
};
use crate::state::app::AppState;
use gpui::{prelude::*, *};
use gpui_component::input::{Input, InputState};

#[derive(Clone)]
pub enum Mode {
    New,
    Edit(i64),
    Note(i64),
}
struct Dialog {
    state: Entity<AppState>,
    panel: Entity<QuickPasteView>,
    mode: Mode,
    input: Entity<InputState>,
    editor: Option<Entity<EditPanel>>,
    close_pending: bool,
    error: Option<String>,
    _subscription: Option<Subscription>,
}
pub fn open(state: Entity<AppState>, panel: Entity<QuickPasteView>, mode: Mode, cx: &mut App) {
    if panel.read(cx).dialog_open {
        return;
    }
    if let Mode::Edit(id) = mode {
        if !state.update(cx, |state, _| state.start_edit_item(id)) {
            return;
        }
    }
    if matches!(mode, Mode::New) {
        state.update(cx, |state, _| state.start_new_item());
    }
    panel.update(cx, |panel, cx| {
        panel.dialog_open = true;
        panel.close_context(cx);
    });
    crate::platform::keyboard_hook::set_enabled(false);
    let state_close = state.clone();
    let panel_close = panel.clone();
    let recovery_state = state.clone();
    let recovery_panel = panel.clone();
    let result = cx.open_window(
        WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(
                    match mode {
                        Mode::New => "添加自定义收藏",
                        Mode::Edit(_) => "编辑收藏",
                        Mode::Note(_) => "设置备注",
                    }
                    .into(),
                ),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(
                    px(600.),
                    px(if matches!(mode, Mode::Edit(_) | Mode::New) {
                        520.
                    } else {
                        280.
                    }),
                ),
                cx,
            ))),
            focus: true,
            show: true,
            ..Default::default()
        },
        move |window, cx| {
            #[cfg(target_os = "windows")]
            {
                use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                if let Ok(handle) = HasWindowHandle::window_handle(window) {
                    if let RawWindowHandle::Win32(handle) = handle.as_raw() {
                        let hwnd = handle.hwnd.get();
                        cx.spawn(async move |_| {
                            Timer::after(std::time::Duration::from_millis(1)).await;
                            unsafe {
                                use windows_sys::Win32::UI::WindowsAndMessaging::*;
                                SetWindowPos(
                                    hwnd as _,
                                    HWND_TOPMOST,
                                    0,
                                    0,
                                    0,
                                    0,
                                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                                );
                            }
                        })
                        .detach();
                    }
                }
            }
            let state_close = state_close.clone();
            let panel_close = panel_close.clone();
            window.on_window_should_close(cx, move |_, cx| {
                finish(&state_close, &panel_close, cx);
                true
            });
            let view = cx.new(|cx| {
                let value = match &mode {
                    Mode::Note(id) => state
                        .read(cx)
                        .db
                        .get_by_id(*id)
                        .ok()
                        .flatten()
                        .map(|item| item.note)
                        .unwrap_or_default(),
                    _ => String::new(),
                };
                let input = cx.new(|cx| {
                    InputState::new(window, cx)
                        .multi_line(matches!(mode, Mode::Note(_)))
                        .default_value(value)
                });
                let editor = matches!(mode, Mode::Edit(_) | Mode::New).then(|| {
                    cx.new(|cx| {
                        EditPanel::new(
                            state.clone(),
                            ClippiTheme::from_settings(&state.read(cx).settings, None),
                            window,
                            cx,
                        )
                    })
                });
                let subscription = editor.as_ref().map(|editor| {
                    cx.subscribe(
                        editor,
                        |this: &mut Dialog, _, event: &EditPanelEvent, cx| {
                            if matches!(this.mode, Mode::New) {
                                if let EditPanelEvent::Saved(Some(id)) = event {
                                    this.state.update(cx, |state, cx| {
                                        if let Ok(Some(item)) = state.db.get_by_id(*id) {
                                            if let Err(error) = state.import_favorites(vec![item]) {
                                                state.show_toast(&error);
                                            }
                                        }
                                        cx.notify();
                                    });
                                }
                            }
                            this.close_pending = true;
                            cx.notify();
                        },
                    )
                });
                if editor.is_none() {
                    input.update(cx, |input, cx| input.focus(window, cx));
                }
                Dialog {
                    state,
                    panel,
                    mode,
                    input,
                    editor,
                    error: None,
                    close_pending: false,
                    _subscription: subscription,
                }
            });
            cx.new(|cx| gpui_component::Root::new(view, window, cx))
        },
    );
    if let Err(error) = result {
        finish(&recovery_state, &recovery_panel, cx);
        log::error!("favorites editor: {error}");
    }
}
fn finish(state: &Entity<AppState>, panel: &Entity<QuickPasteView>, cx: &mut App) {
    state.update(cx, |state, _| state.cancel_edit_item());
    panel.update(cx, |panel, cx| {
        panel.dialog_open = false;
        panel.reset_scroll(cx);
    });
    crate::platform::keyboard_hook::set_enabled(
        state.read(cx).quick_window_visible && panel.read(cx).takes_keyboard(cx),
    );
}
impl Dialog {
    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        self.state.update(cx, |state, cx| {
            match &self.mode {
                Mode::Note(id) => state.update_note(*id, &text),
                _ => {}
            }
            state.settings.save();
            state.reload_quick_items();
            cx.notify();
        });
        finish(&self.state, &self.panel, cx);
        window.remove_window();
    }
}
impl Render for Dialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.close_pending {
            self.close_pending = false;
            finish(&self.state, &self.panel, cx);
            let handle = window.window_handle();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            });
        }
        let theme = ClippiTheme::from_settings(&self.state.read(cx).settings, None);
        if let Some(editor) = &self.editor {
            return div().size_full().child(editor.clone()).into_any_element();
        }
        div()
            .size_full()
            .p(px(16.))
            .flex()
            .flex_col()
            .gap(px(12.))
            .bg(theme.bg)
            .text_color(theme.text_1)
            .text_size(fs(13.))
            .child(Input::new(&self.input).h(px(140.)))
            .when_some(self.error.clone(), |view, error| {
                view.child(div().text_color(theme.danger).child(error))
            })
            .child(
                div()
                    .id("favorite-editor-save")
                    .p(px(8.))
                    .rounded(px(5.))
                    .bg(theme.accent_soft)
                    .cursor_pointer()
                    .child("保存")
                    .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
            )
            .into_any_element()
    }
}
