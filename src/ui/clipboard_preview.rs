//! External hover preview; the tooltip lifecycle owns delay and dismissal.
use super::{font::fs, theme::ClippiTheme};
use crate::core::types::{ClipboardItem, ContentType, FileData, RichData};
use gpui::{prelude::*, *};
use std::{cell::Cell, rc::Rc};

#[derive(Default)]
pub struct PreviewController {
    popup: Cell<Option<WindowHandle<PreviewPanel>>>,
    hwnd: Cell<isize>,
    generation: Cell<u64>,
}

pub type ActivePreview = Rc<PreviewController>;

pub fn dismiss(active: &ActivePreview, _: &mut App) {
    active
        .generation
        .set(active.generation.get().wrapping_add(1));
    #[cfg(target_os = "windows")]
    if active.hwnd.get() != 0 {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::ShowWindow(
                active.hwnd.get() as _,
                windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE,
            );
        }
    }
}

fn render(
    item: &ClipboardItem,
    privacy: &[String],
    theme: &ClippiTheme,
    font_family: SharedString,
    measuring: bool,
    width: Option<Pixels>,
) -> AnyElement {
    let mut preview = div()
        .max_w(px(360.))
        .when_some(width, |preview, width| preview.w(width))
        .flex()
        .flex_col()
        .gap(px(8.))
        .font_family(font_family)
        .flex_shrink_0()
        .text_size(fs(12.))
        .line_height(px(18.))
        .text_color(theme.text_1);
    if !item.note.is_empty() {
        preview = preview.child(
            div()
                .text_color(theme.accent)
                .child(format!("备注：{}", item.note)),
        );
    }
    if item.content_type == ContentType::Image
        && RichData::from_json(&item.rich_data).remote_host.is_none()
        && !item.image_path.is_empty()
    {
        let image_width = (item.image_width as f32).max(1.);
        let image_height = (item.image_height as f32).max(1.);
        let scale = (360. / image_width).min(260. / image_height).min(1.);
        let dimensions = size(px(image_width * scale), px(image_height * scale));
        let image = if measuring {
            // Image loading needs a rendering view; layout-only measurement has none.
            div()
                .w(dimensions.width)
                .h(dimensions.height)
                .into_any_element()
        } else {
            // Load the source on hover so the popup has enough detail at high DPI.
            img(std::path::PathBuf::from(&item.image_path))
                .w(dimensions.width)
                .h(dimensions.height)
                .object_fit(ObjectFit::Contain)
                .into_any_element()
        };
        preview = preview.child(image);
    } else if item.content_type == ContentType::File {
        let files = FileData::from_json(&item.file_data).files;
        preview = preview.children(files.iter().take(10).map(|file| {
            let path = std::path::Path::new(&file.path);
            let kind = crate::core::file_shelf::classify(path, file.is_dir);
            div()
                .flex()
                .gap(px(7.))
                .items_center()
                .child(if measuring {
                    div().size(px(24.)).into_any_element()
                } else {
                    super::file_visual::icon(path, kind, theme, 24.).into_any_element()
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.))
                        .truncate()
                        .child(file.name.clone()),
                )
                .child(
                    div()
                        .text_color(theme.text_2)
                        .child(super::file_visual::label(path, kind)),
                )
        }));
        if files.len() > 10 {
            preview = preview.child(format!("共 {} 项", files.len()));
        }
    } else {
        let text = crate::core::secret::sensitive_preview_to_text_with_types(
            &item.full_text,
            &item.meta_type,
            privacy,
        );
        preview = preview.child(
            div()
                .w_full()
                .child(text.trim_end_matches(['\r', '\n']).to_owned()),
        );
    }
    preview.into_any_element()
}

struct PreviewPanel {
    item: Option<ClipboardItem>,
    privacy: Vec<String>,
    theme: ClippiTheme,
    content_width: Pixels,
    font_family: SharedString,
}
impl Render for PreviewPanel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .rounded(px(8.))
            .overflow_hidden()
            .bg(self.theme.surface)
            .border(px(1.))
            .border_color(self.theme.divider)
            .flex()
            .flex_col()
            .justify_center()
            .px(px(10.))
            .py(px(6.))
            .child(match &self.item {
                Some(item) => render(
                    item,
                    &self.privacy,
                    &self.theme,
                    self.font_family.clone(),
                    false,
                    Some(self.content_width),
                ),
                None => div().child("条目不可用").into_any_element(),
            })
    }
}

struct PreviewLifetime {
    generation: u64,
}
impl Render for PreviewLifetime {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size(px(0.))
    }
}

pub fn build(
    item: Option<ClipboardItem>,
    privacy: Vec<String>,
    theme: ClippiTheme,
    window: &mut Window,
    cx: &mut App,
    active: ActivePreview,
) -> AnyView {
    dismiss(&active, cx);
    #[cfg(target_os = "windows")]
    let owner_hwnd = {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        match HasWindowHandle::window_handle(window).map(|handle| handle.as_raw()) {
            Ok(RawWindowHandle::Win32(handle)) => handle.hwnd.get(),
            _ => 0,
        }
    };
    let owner = window.bounds();
    let screen = window
        .display(cx)
        .map(|display| display.bounds())
        .unwrap_or(owner);
    let font_family = gpui_component::Theme::global(cx).font_family.clone();
    // Measure the same content used by the popup, including wrapping and file rows.
    let mut content = match &item {
        Some(item) => render(item, &privacy, &theme, font_family.clone(), true, None),
        None => div().child("条目不可用").into_any_element(),
    };
    let measured = content.layout_as_root(
        size(AvailableSpace::MaxContent, AvailableSpace::MaxContent),
        window,
        cx,
    );
    let width = (measured.width + px(22.)).max(px(48.)).min(px(382.));
    // Reflow at the actual popup width before measuring height. MaxContent alone
    // can report a single-line height even when the displayed text wraps.
    let content_width = width - px(22.);
    let mut wrapped = match &item {
        Some(item) => render(
            item,
            &privacy,
            &theme,
            font_family.clone(),
            true,
            Some(content_width),
        ),
        None => div().child("条目不可用").into_any_element(),
    };
    let measured = wrapped.layout_as_root(
        size(
            AvailableSpace::Definite(content_width),
            AvailableSpace::MaxContent,
        ),
        window,
        cx,
    );
    let height = (measured.height + px(14.)).min(screen.size.height);
    let gap = px(8.);
    let left = owner.origin.x - gap - width;
    let x = if left >= screen.origin.x {
        left
    } else {
        owner.origin.x + owner.size.width + gap
    };
    let y = (owner.origin.y + window.mouse_position().y)
        .max(screen.origin.y)
        .min(screen.origin.y + screen.size.height - height);
    let generation = active.generation.get();
    let controller = active.clone();
    // Window registry updates run after the owner's current layout/event callback.
    cx.defer(move |cx| {
        if controller.generation.get() != generation {
            return;
        }
        #[cfg(target_os = "windows")]
        unsafe {
            use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
            if owner_hwnd == 0 || IsWindowVisible(owner_hwnd as _) == 0 {
                dismiss(&controller, cx);
                return;
            }
        }
        let popup = match controller.popup.get() {
            Some(popup) => popup,
            None => {
                let result = cx.open_window(
                    WindowOptions {
                        kind: WindowKind::PopUp,
                        titlebar: None,
                        window_background: WindowBackgroundAppearance::Transparent,
                        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                            point(x, y),
                            size(width, height),
                        ))),
                        focus: false,
                        show: false,
                        is_resizable: false,
                        is_minimizable: false,
                        ..Default::default()
                    },
                    |window, cx| {
                        #[cfg(target_os = "windows")]
                        {
                            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
                            if let Ok(handle) = HasWindowHandle::window_handle(window) {
                                if let RawWindowHandle::Win32(handle) = handle.as_raw() {
                                    let hwnd = handle.hwnd.get();
                                    crate::platform::station_ball::configure(hwnd, true);
                                    // Owned popups are hidden by Windows together with their owner.
                                    unsafe {
                                        windows_sys::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                                            hwnd as _,
                                            windows_sys::Win32::UI::WindowsAndMessaging::GWLP_HWNDPARENT,
                                            owner_hwnd,
                                        );
                                    }
                                    controller.hwnd.set(hwnd);
                                }
                            }
                        }
                        cx.new(|_| PreviewPanel {
                            item: None,
                            privacy: Vec::new(),
                            theme: theme.clone(),
                            content_width,
                            font_family: font_family.clone(),
                        })
                    },
                );
                match result {
                    Ok(popup) => {
                        controller.popup.set(Some(popup));
                        popup
                    }
                    Err(error) => {
                        log::error!("Failed to create clipboard preview: {error}");
                        return;
                    }
                }
            }
        };
        if let Err(error) = popup.update(cx, |panel, window, cx| {
            panel.item = item;
            panel.privacy = privacy;
            panel.theme = theme;
            panel.content_width = content_width;
            panel.font_family = font_family;
            window.resize(size(width, height));
            cx.notify();
            #[cfg(target_os = "windows")]
            {
                let scale = window.scale_factor();
                crate::platform::station_ball::place(
                    controller.hwnd.get(),
                    (f32::from(x) * scale).round() as i32,
                    (f32::from(y) * scale).round() as i32,
                    (f32::from(width) * scale).ceil() as i32,
                    (f32::from(height) * scale).ceil() as i32,
                    true,
                );
            }
        }) {
            controller.popup.set(None);
            controller.hwnd.set(0);
            log::error!("Failed to update clipboard preview: {error}");
        }
    });
    cx.new(|cx| {
        cx.on_release(move |this: &mut PreviewLifetime, cx| {
            if active.generation.get() == this.generation {
                dismiss(&active, cx);
            }
        })
        .detach();
        PreviewLifetime { generation }
    })
    .into()
}
