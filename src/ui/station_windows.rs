//! Independent local file library, desktop drop ball, and transient copy toast.
use super::{
    file_shelf::FileShelf,
    font::fs,
    theme::ClippiTheme,
    window_manager::WindowManager,
};
use crate::{
    core::types::{ClipboardItem, ContentType, FileData, FileInfo},
    platform::station_drop,
    state::app::AppState,
};
use gpui::{prelude::*, *};
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock, atomic::AtomicBool},
    time::{Duration, Instant},
};

const BALL_SIZE: f32 = 76.;
const TOAST_PADDING: f32 = 22.;
const TOAST_MAX_WIDTH: f32 = 320.;
const DEFAULT_STATION_SIZE: (f32, f32) = (700., 600.);

fn station_size(width: f32, height: f32, position: Option<(i32, i32)>) -> (f32, f32) {
    let anchor = position.unwrap_or_else(|| {
        crate::platform::monitor::get_cursor_pos().unwrap_or((0, 0))
    });
    let area = crate::platform::monitor::get_work_area_logical_size(anchor.0, anchor.1);
    (
        crate::core::frontend::resolve_saved_dimension(
            width,
            DEFAULT_STATION_SIZE.0,
            area.map(|size| size.0),
            460.0,
            f32::MAX,
        ),
        crate::core::frontend::resolve_saved_dimension(
            height,
            DEFAULT_STATION_SIZE.1,
            area.map(|size| size.1),
            320.0,
            f32::MAX,
        ),
    )
}

fn native_handle(window: &Window) -> isize {
    #[cfg(target_os = "windows")]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        if let Ok(handle) = HasWindowHandle::window_handle(window) {
            if let RawWindowHandle::Win32(handle) = handle.as_raw() {
                return handle.hwnd.get();
            }
        }
    }
    0
}

pub struct StationWindows {
    state: Entity<AppState>,
    manager: Entity<WindowManager>,
    ball_view: Entity<BallView>,
    shelf: Entity<FileShelf>,
    shelf_window: AnyWindowHandle,
    shelf_hwnd: isize,
    shelf_show_task: Option<Task<()>>,
    ball_window: AnyWindowHandle,
    ball_hwnd: isize,
    toast_window: AnyWindowHandle,
    toast: Entity<CopyToast>,
    toast_hwnd: isize,
    queue_window: AnyWindowHandle,
    queue_view: Entity<super::copy_queue_view::CopyQueueView>,
    queue_hwnd: isize,
    queue_position: Option<(i32, i32, i32, i32)>,
    _ball_drop_task: Task<()>,
    drop_enabled: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    _registration: Option<station_drop::Registration>,
    visible: bool,
    toast_position: Option<(i32, i32, i32, i32)>,
    toast_shown: bool,
}

// The circular icon has an antialiased alpha edge and its own brown background.
fn ball_icon_image(flashing: bool, scale: f32) -> Arc<RenderImage> {
    type IconCache = std::collections::HashMap<(bool, u32), Arc<RenderImage>>;
    static ICONS: OnceLock<std::sync::Mutex<IconCache>> = OnceLock::new();
    let diameter = (68. * scale).round().max(1.) as u32;
    let mut icons = ICONS.get_or_init(Default::default).lock().unwrap();
    icons
        .entry((flashing, diameter))
        .or_insert_with(|| {
            let bytes: &[u8] = if flashing {
                include_bytes!("../../assets/floating_ball_icon_lit.png")
            } else {
                include_bytes!("../../assets/floating_ball_icon.png")
            };
            // Prefilter at the physical display size so the GPU does not undersample the edge.
            let source =
                image::load_from_memory(bytes).expect("embedded floating icon must decode");
            let mut pixels = source
                .resize_exact(diameter, diameter, image::imageops::FilterType::Lanczos3)
                .into_rgba8();
            for pixel in pixels.pixels_mut() {
                pixel.0.swap(0, 2);
            }
            Arc::new(RenderImage::new([image::Frame::new(pixels)]))
        })
        .clone()
}

struct BallView {
    state: Entity<AppState>,
    flashing: bool,
    _drop_subscription: Subscription,
    _flash_task: Option<Task<()>>,
}
impl BallView {
    fn new(state: Entity<AppState>, shelf: Entity<FileShelf>, window: AnyWindowHandle, cx: &mut Context<Self>) -> Self {
        let subscription = cx.subscribe(
            &shelf,
            move |this, _, _: &super::file_shelf::BallDropAdded, cx| {
                this.flashing = true;
                refresh_ball(window, cx);
                this._flash_task = Some(cx.spawn(async move |weak, cx| {
                    Timer::after(Duration::from_millis(450)).await;
                    let _ = weak.update(cx, |this, cx| {
                        this.flashing = false;
                        refresh_ball(window, cx);
                    });
                }));
            },
        );
        Self {
            state,
            flashing: false,
            _drop_subscription: subscription,
            _flash_task: None,
        }
    }
}
fn refresh_ball(handle: AnyWindowHandle, cx: &mut App) {
    let _ = handle.update(cx, |_, window, _| {
        window.refresh();
        #[cfg(target_os = "windows")]
        crate::platform::station_ball::repaint(native_handle(window));
    });
}

impl Render for BallView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let theme = ClippiTheme::from_settings(&state.settings, None);
        let recording = state.continuous_copy.recording;
        div()
            .size_full()
            .relative()
            .p(px(4.))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .size_full()
                    .relative()
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(img(ball_icon_image(self.flashing, window.scale_factor())).size_full())
                    .when(recording, |ball| {
                        ball.child(
                            div()
                                .absolute()
                                .right(px(8.))
                                .top(px(8.))
                                .size(px(10.))
                                .rounded_full()
                                .bg(rgb(0xef4444))
                                .border(px(2.))
                                .border_color(theme.surface),
                        )
                    }),
            )
    }
}

pub fn show_ball_help(state: &AppState) {
    #[cfg(target_os = "windows")]
    {
        let shortcut = if state.settings.continuous_paste_hotkey.is_empty() {
            "未设置，请到设置 → 快捷键配置".to_string()
        } else {
            crate::platform::hotkey::hotkey_display(&state.settings.continuous_paste_hotkey)
        };
        let text = format!(
            "单击：立即打开剪贴板。\n双击：打开收藏面板。\n长按 250 毫秒：打开文件中转站，失焦时关闭窗口。\n拖动图标：移动并记住位置。\n拖入文件、文件夹或文字：添加到文件中转站。\n\n滚轮向上：开始记录连续复制。红点表示正在记录。\n滚轮向下：停止记录，并在球旁显示复制列表。\n连续粘贴快捷键：{shortcut}\n每按一次粘贴下一条，按照复制顺序前进。\n\n复制内容后会弹出预览提示；连续复制期间暂停普通提示，停止后显示列表。\n前台全屏时自动隐藏悬浮球。\n在设置中可关闭悬浮球、修改连续粘贴快捷键。"
        );
        std::thread::spawn(move || {
            let title: Vec<u16> = "悬浮球帮助\0".encode_utf16().collect();
            let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            unsafe {
                use windows_sys::Win32::UI::WindowsAndMessaging::*;
                MessageBoxW(
                    std::ptr::null_mut(),
                    text.as_ptr(),
                    title.as_ptr(),
                    MB_OK | MB_ICONINFORMATION | MB_TOPMOST | MB_SETFOREGROUND,
                );
            }
        });
    }
}

struct CopyToast {
    state: Entity<AppState>,
    wm: Entity<WindowManager>,
    entries: std::collections::VecDeque<CopyBubble>,
    tail_right: bool,
}
const BUBBLE_TAIL: f32 = 8.;
const BUBBLE_GAP: f32 = 8.;
struct CopyBubble {
    item: ClipboardItem,
    content: ToastContent,
    extent: Size<Pixels>,
    expires: Instant,
}
enum ToastContent {
    Text(String),
    Files(Vec<FileInfo>),
    Image(PathBuf, f32, f32),
}
impl CopyToast {
    fn content(&self, item: &ClipboardItem, cx: &App) -> ToastContent {
        if item.content_type == ContentType::File {
            let files = FileData::from_json(&item.file_data).files;
            if !files.is_empty() {
                return ToastContent::Files(files);
            }
        }
        let path = PathBuf::from(&item.image_path);
        if item.content_type == ContentType::Image && path.is_file() {
            let width = item.image_width.max(1) as f32;
            let height = item.image_height.max(1) as f32;
            let factor = (240. / width).min(180. / height).min(1.);
            return ToastContent::Image(
                path,
                (width * factor).max(24.),
                (height * factor).max(24.),
            );
        }
        let text = crate::core::secret::sensitive_preview_to_text_with_types(
            &item.full_text,
            &item.meta_type,
            &self.state.read(cx).settings.privacy_protection_types,
        )
        .chars()
        .take(160)
        .collect::<String>();
        ToastContent::Text(if text.trim().is_empty() {
            "已复制内容".into()
        } else {
            text
        })
    }
    fn dimensions(content: &ToastContent, window: &Window, cx: &App) -> Size<Pixels> {
        use gpui_component::ActiveTheme;
        let mut style = window.text_style();
        style.font_family = cx.theme().font_family.clone();
        let measure = |text: &str, font_size: Pixels, wrap: Option<Pixels>| {
            let text: SharedString = text.to_string().into();
            let runs = [style.to_run(text.len())];
            window
                .text_system()
                .shape_text(text, font_size, &runs, wrap, Some(8))
                .map(|lines| {
                    lines.iter().fold((0f32, 0f32), |(width, height), line| {
                        let extent = line.size(fs(17.));
                        (
                            width.max(f32::from(extent.width)),
                            height + f32::from(extent.height),
                        )
                    })
                })
                .unwrap_or((80., f32::from(fs(17.))))
        };
        let (width, height) = match content {
            ToastContent::Text(text) => {
                let width =
                    (measure(&text, fs(12.), None).0 + TOAST_PADDING).clamp(44., TOAST_MAX_WIDTH);
                let height = measure(&text, fs(12.), Some(px(width - TOAST_PADDING))).1;
                (width, (height + TOAST_PADDING).clamp(36., 180.))
            }
            ToastContent::Files(files) => {
                let width = files
                    .iter()
                    .take(3)
                    .map(|file| {
                        let path = PathBuf::from(&file.path);
                        let kind = crate::core::file_shelf::classify(&path, file.is_dir);
                        measure(&file.name, fs(12.), None).0
                            + measure(&super::file_visual::label(&path, kind), fs(10.), None).0
                            + 34.
                    })
                    .fold(0f32, f32::max);
                (
                    (width + TOAST_PADDING).clamp(120., TOAST_MAX_WIDTH),
                    TOAST_PADDING + files.len().min(3) as f32 * 23. - 1.,
                )
            }
            ToastContent::Image(_, width, height) => {
                (width + TOAST_PADDING, height + TOAST_PADDING)
            }
        };
        size(px(width.ceil()), px(height.ceil()))
    }
}
impl CopyToast {
    fn push(&mut self, item: ClipboardItem, window: &Window, cx: &App) {
        let content = self.content(&item, cx);
        let extent = Self::dimensions(&content, window, cx);
        self.entries.push_back(CopyBubble {
            item,
            content,
            extent,
            expires: Instant::now() + Duration::from_secs(3),
        });
        while self.entries.len() > 6 {
            self.entries.pop_front();
        }
    }
    fn extent(&self) -> Option<(Size<Pixels>, f32, f32)> {
        let last = self.entries.back()?;
        let bubble_width = self
            .entries
            .iter()
            .map(|entry| f32::from(entry.extent.width))
            .fold(0f32, f32::max)
            + BUBBLE_TAIL;
        let bubble_height = self
            .entries
            .iter()
            .map(|entry| f32::from(entry.extent.height))
            .sum::<f32>()
            + self.entries.len().saturating_sub(1) as f32 * BUBBLE_GAP;
        Some((
            size(px(bubble_width), px(bubble_height)),
            f32::from(last.extent.height),
            bubble_height,
        ))
    }
    fn prune(&mut self, max_height: f32) -> bool {
        let old = self.entries.len();
        let now = Instant::now();
        self.entries.retain(|entry| entry.expires > now);
        while self.entries.len() > 1
            && self
                .extent()
                .is_some_and(|(extent, _, _)| f32::from(extent.height) > max_height)
        {
            self.entries.pop_front();
        }
        old != self.entries.len()
    }
}

fn bubble_tail(tail_right: bool, theme: &ClippiTheme) -> impl IntoElement {
    let fill = theme.surface;
    let border = theme.divider;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let x = bounds.origin.x;
            let y = bounds.origin.y;
            let (base, tip) = if tail_right {
                (x, x + px(10.))
            } else {
                (x + px(10.), x)
            };
            let start = point(base, y);
            let middle = point(tip, y + px(8.));
            let end = point(base, y + px(16.));
            let mut triangle = PathBuilder::fill();
            triangle.move_to(start);
            triangle.line_to(middle);
            triangle.line_to(end);
            triangle.close();
            if let Ok(path) = triangle.build() {
                window.paint_path(path, fill);
            }
            let mut outline = PathBuilder::stroke(px(1.));
            outline.move_to(start);
            outline.line_to(middle);
            outline.line_to(end);
            if let Ok(path) = outline.build() {
                window.paint_path(path, border);
            }
        },
    )
    .w(px(10.))
    .h(px(16.))
}

fn copy_bubble(
    entry: &CopyBubble,
    tail_right: bool,
    theme: &ClippiTheme,
    wm: Entity<WindowManager>,
    _cx: &mut Context<CopyToast>,
) -> AnyElement {
    let content = match &entry.content {
        ToastContent::Text(text) => div()
            .w_full()
            .text_size(fs(12.))
            .line_height(fs(17.))
            .text_color(theme.text_1)
            .child(text.clone())
            .into_any_element(),
        ToastContent::Image(path, width, height) => img(path.clone())
            .w(px(*width))
            .h(px(*height))
            .object_fit(ObjectFit::Contain)
            .into_any_element(),
        ToastContent::Files(files) => div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(1.))
            .children(files.iter().take(3).map(|file| {
                let path = PathBuf::from(&file.path);
                let kind = crate::core::file_shelf::classify(&path, file.is_dir);
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .h(px(22.))
                    .child(super::file_visual::icon(&path, kind, theme, 22.))
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .overflow_hidden()
                            .text_color(theme.text_1)
                            .text_size(fs(12.))
                            .truncate()
                            .child(file.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(theme.text_2)
                            .text_size(fs(10.))
                            .child(super::file_visual::label(&path, kind)),
                    )
            }))
            .into_any_element(),
    };
    div()
        .relative()
        .on_mouse_down(MouseButton::Right, {
            let item = entry.item.clone();
            move |_, _, cx| {
                let wm = wm.clone();
                let item = item.clone();
                cx.defer(move |cx| {
                    wm.update(cx, |wm, cx| wm.open_toast_item_menu(item, cx));
                });
            }
        })
        .flex_shrink_0()
        .w(entry.extent.width + px(BUBBLE_TAIL))
        .h(entry.extent.height)
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .when(tail_right, |body| body.left_0())
                .when(!tail_right, |body| body.right_0())
                .w(entry.extent.width)
                .rounded(px(10.))
                .overflow_hidden()
                .bg(theme.surface)
                .border(px(1.))
                .border_color(theme.divider)
                .p(px(10.))
                .flex()
                .items_center()
                .justify_center()
                .child(content),
        )
        .child(
            div()
                .absolute()
                .top((entry.extent.height - px(16.)) / 2.)
                .when(tail_right, |tail| tail.right_0())
                .when(!tail_right, |tail| tail.left_0())
                .child(bubble_tail(tail_right, theme)),
        )
        .into_any_element()
}
impl Render for CopyToast {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui_component::ActiveTheme;
        let theme = ClippiTheme::from_settings(&self.state.read(cx).settings, None);
        div()
            .font_family(cx.theme().font_family.clone())
            .size_full()
            .flex()
            .flex_col()
            .justify_end()
            .gap(px(BUBBLE_GAP))
            .when(self.tail_right, |stack| stack.items_end())
            .when(!self.tail_right, |stack| stack.items_start())
            .children(self.entries.iter().map(|entry| {
                copy_bubble(entry, self.tail_right, &theme, self.wm.clone(), cx)
            }))
    }
}

impl StationWindows {
    pub fn toast_deadline(&self, cx: &App) -> Option<Instant> {
        self.toast_shown.then(|| self.toast.read(cx).entries.front().map(|entry| entry.expires)).flatten()
    }

    pub fn has_visible_surface(&self) -> bool {
        self.visible || self.toast_shown
    }

    #[cfg(target_os = "windows")]
    pub fn guard_visibility(&self, shelf_visible: bool, queue_visible: bool) {
        use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;

        for (hwnd, should_show) in [
            (self.shelf_hwnd, shelf_visible),
            (self.queue_hwnd, queue_visible),
        ] {
            if hwnd != 0
                && !should_show
                && unsafe { IsWindowVisible(hwnd as *mut std::ffi::c_void) } != 0
            {
                crate::platform::station_ball::hide(hwnd);
            }
        }
    }

    pub fn add_clipboard_item(&mut self, item: &crate::core::types::ClipboardItem, cx: &mut App) {
        self.shelf
            .update(cx, |shelf, cx| shelf.add_clipboard_item(item, cx));
    }

    #[cfg(target_os = "windows")]
    pub fn on_topology_change(&mut self, cx: &mut App) {
        use crate::platform::station_ball as native;

        if self.visible {
            if let (Some((position, _, _, _)), Some(bounds)) = (
                self.ball_layout(cx),
                native::rect(self.ball_hwnd),
            ) {
                let width = bounds.right - bounds.left;
                let height = bounds.bottom - bounds.top;
                native::place(self.ball_hwnd, position.0, position.1, width, height, true);
            }
        }
        if let Some((position, _, _, _)) = self.ball_layout(cx) {
            self.state.update(cx, |state, _| {
                if (state.settings.file_station_ball_x, state.settings.file_station_ball_y) != position {
                    state.settings.file_station_ball_x = position.0;
                    state.settings.file_station_ball_y = position.1;
                    state.settings.save();
                }
            });
        }

        let shelf_visible = self.state.read(cx).file_station_visible;
        if shelf_visible {
            let (width, height, position) = {
                let state = self.state.read(cx);
                let position = state.settings.file_station_position;
                let (width, height) = station_size(
                    state.settings.file_station_width,
                    state.settings.file_station_height,
                    position,
                );
                (width, height, position)
            };
            native::position_station(self.shelf_hwnd, width, height, position);
        }
    }
    fn create_shelf(state: &Entity<AppState>, manager: &Entity<WindowManager>, cx: &mut App) -> Result<(Entity<FileShelf>, AnyWindowHandle, isize), String> {
        let (width, height, saved_position) = {
            let state = state.read(cx);
            let saved_position = state.settings.file_station_position;
            let (width, height) = station_size(
                state.settings.file_station_width,
                state.settings.file_station_height,
                saved_position,
            );
            (width, height, saved_position)
        };
        let (bounds, initial_position) = {
            let cursor = crate::platform::monitor::get_cursor_pos().unwrap_or((0, 0));
            let anchor = saved_position.unwrap_or(cursor);
            let area = crate::platform::monitor::get_monitor_work_area(anchor.0, anchor.1);
            let scale = crate::platform::monitor::get_scale_factor(anchor.0, anchor.1);
            let physical_width = (width * scale).round() as i32;
            let physical_height = (height * scale).round() as i32;
            let (x, y) = if let Some(area) = area {
                let (x, y) = saved_position.unwrap_or((
                    area.x + (area.width - physical_width).max(0) / 2,
                    area.y + (area.height - physical_height).max(0) / 2,
                ));
                (
                    x.clamp(area.x, (area.x + area.width - physical_width).max(area.x)),
                    y.clamp(area.y, (area.y + area.height - physical_height).max(area.y)),
                )
            } else {
                (0, 0)
            };
            (
                Bounds::new(
                    point(px(x as f32 / scale), px(y as f32 / scale)),
                    size(px(width), px(height)),
                ),
                (x, y),
            )
        };
        let options = WindowOptions {
            window_background: WindowBackgroundAppearance::Opaque,
            titlebar: Some(TitlebarOptions {
                title: Some("Clippi 文件中转站".into()),
                appears_transparent: false,
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            window_min_size: Some(size(px(460.), px(320.))),
            show: false,
            focus: false,
            is_resizable: true,
            is_movable: true,
            ..Default::default()
        };
        let state_for_shelf = state.clone();
        let manager_for_shelf = manager.clone();
        let mut shelf_result = None;
        let mut shelf_hwnd = 0;
        let shelf_window = cx
            .open_window(options, |window, cx| {
                shelf_hwnd = native_handle(window);
                #[cfg(target_os = "windows")]
                crate::platform::station_ball::install_context_menu(shelf_hwnd);
                #[cfg(target_os = "windows")]
                crate::platform::station_ball::configure_station(shelf_hwnd);
                let shelf = cx.new(|cx| {
                    FileShelf::new(state_for_shelf.clone(), manager_for_shelf, window, cx)
                });
                shelf_result = Some(shelf.clone());
                let state_close = state_for_shelf.clone();
                let shelf_close = shelf.clone();
                window.on_window_should_close(cx, move |_window, cx| {
                    state_close.update(cx, |state, cx| {
                        #[cfg(not(target_os = "windows"))]
                        {
                            let size = _window.bounds().size;
                            let cursor = crate::platform::monitor::get_cursor_pos().unwrap_or((0, 0));
                            if let Some((area_width, area_height)) =
                                crate::platform::monitor::get_work_area_logical_size(cursor.0, cursor.1)
                            {
                                state.settings.file_station_width = crate::core::frontend::size_ratio(
                                    f32::from(size.width), area_width,
                                ).unwrap_or(state.settings.file_station_width);
                                state.settings.file_station_height = crate::core::frontend::size_ratio(
                                    f32::from(size.height), area_height,
                                ).unwrap_or(state.settings.file_station_height);
                            }
                            state.settings.save();
                        }
                        state.file_station_visible = false;
                        cx.notify();
                    });
                    shelf_close.update(cx, |shelf, cx| shelf.release_ui_resources(cx));
                    true
                });
                cx.new(|cx| gpui_component::Root::new(shelf, window, cx))
            })
            .map_err(|error| error.to_string())?;
        let shelf = shelf_result.ok_or("file station view missing")?;
        if saved_position.is_some() {
            state.update(cx, |state, _cx| {
                if state.settings.file_station_position != Some(initial_position) {
                    state.settings.file_station_position = Some(initial_position);
                    state.settings.save();
                }
            });
        }

        Ok((shelf, shelf_window.into(), shelf_hwnd))
    }

    pub fn create(
        state: Entity<AppState>,
        manager: Entity<WindowManager>,
        cx: &mut App,
    ) -> Result<Self, String> {
        let (shelf, shelf_window, shelf_hwnd) = Self::create_shelf(&state, &manager, cx)?;

        let popup = |width, height| WindowOptions {
            kind: WindowKind::PopUp,
            titlebar: None,
            window_background: WindowBackgroundAppearance::Transparent,
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(width), px(height)),
                cx,
            ))),
            show: false,
            focus: false,
            is_resizable: false,
            is_minimizable: false,
            ..Default::default()
        };
        let (sender, receiver) = async_channel::unbounded();
        let drop_manager = manager.downgrade();
        let ball_drop_task = cx.spawn(async move |cx| {
            while let Ok(payload) = receiver.recv().await {
                if drop_manager.update(cx, |wm, cx| {
                    wm.accept_station_drop(payload, cx);
                }).is_err() { break; }
            }
        });
        let drop_enabled = Arc::new(AtomicBool::new(false));
        let mut ball_hwnd = 0;
        #[cfg(target_os = "windows")]
        let mut registration = None;
        let ball_state = state.clone();
        let ball_options = popup(BALL_SIZE, BALL_SIZE);
        let toast_options = popup(44., 40.);
        let mut ball_view = None;
        let ball_window = cx
            .open_window(ball_options, |window, cx| {
                ball_hwnd = native_handle(window);
                #[cfg(target_os = "windows")]
                {
                    crate::platform::station_ball::configure(ball_hwnd, false);
                    if let Err(error) = gpui::set_on_demand_paint(window) {
                        log::warn!("could not enable on-demand ball repaint: {error}");
                    }
                    registration =
                        station_drop::install(ball_hwnd, sender, drop_enabled.clone()).ok();
                }
                #[cfg(not(target_os = "windows"))]
                drop(sender);
                let window_handle = window.window_handle();
                let view = cx.new(|cx| BallView::new(ball_state, shelf.clone(), window_handle, cx));
                ball_view = Some(view.clone());
                cx.new(|cx| gpui_component::Root::new(view, window, cx))
            })
            .map_err(|error| error.to_string())?;
        let mut toast_result = None;
        let mut toast_hwnd = 0;
        let toast_state = state.clone();
        let toast_window = cx
            .open_window(toast_options, |window, cx| {
                toast_hwnd = native_handle(window);
                #[cfg(target_os = "windows")]
                crate::platform::station_ball::configure(toast_hwnd, true);
                let view = cx.new(|_| CopyToast {
                    state: toast_state,
                    wm: manager.clone(),
                    entries: std::collections::VecDeque::new(),
                    tail_right: true,
                });
                toast_result = Some(view.clone());
                view
            })
            .map_err(|error| error.to_string())?;
        let mut queue_hwnd = 0;
        let mut queue_view = None;
        let queue_state = state.clone();
        let queue_options = WindowOptions {
            kind: WindowKind::PopUp,
            titlebar: None,
            window_background: WindowBackgroundAppearance::Transparent,
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(420.), px(34.)),
                cx,
            ))),
            show: false,
            focus: false,
            is_resizable: false,
            is_minimizable: false,
            ..Default::default()
        };
        let queue_window = cx
            .open_window(queue_options, |window, cx| {
                queue_hwnd = native_handle(window);
                #[cfg(target_os = "windows")]
                crate::platform::station_ball::configure_queue(queue_hwnd);
                let view = cx.new(|_| super::copy_queue_view::CopyQueueView { state: queue_state, dragging: None });
                queue_view = Some(view.clone());
                view
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            manager,
            ball_view: ball_view.ok_or("ball view missing")?,
            state,
            shelf,
            shelf_window: shelf_window.into(),
            shelf_hwnd,
            shelf_show_task: None,
            ball_window: ball_window.into(),
            ball_hwnd,
            toast_window: toast_window.into(),
            toast_hwnd,
            queue_window: queue_window.into(),
            queue_view: queue_view.ok_or("copy queue missing")?,
            queue_hwnd,
            queue_position: None,
            toast: toast_result.ok_or("copy toast view missing")?,
            _ball_drop_task: ball_drop_task,
            drop_enabled,
            #[cfg(target_os = "windows")]
            _registration: registration,
            visible: false,
            toast_position: None,
            toast_shown: false,
        })
    }

    #[cfg(target_os = "windows")]
    fn ball_layout(
        &self,
        cx: &App,
    ) -> Option<((i32, i32), crate::platform::monitor::MonitorRect, f32, i32)> {
        use crate::platform::monitor;
        let state = self.state.read(cx);
        let saved_position = (
            state.settings.file_station_ball_x,
            state.settings.file_station_ball_y,
        );
        let cursor = monitor::get_cursor_pos().unwrap_or((0, 0));
        let anchor = if saved_position == (-1, -1) {
            cursor
        } else {
            saved_position
        };
        let area = monitor::get_monitor_work_area(
            anchor.0,
            anchor.1,
        );
        let area = area?;
        let scale = monitor::get_scale_factor(anchor.0, anchor.1);
        let diameter = state.settings.file_station_ball_size.round().clamp(40.0, 160.0) as i32;
        let mut position = if saved_position == (-1, -1) {
            (
                area.x + area.width - diameter - 20,
                area.y + area.height - diameter - 80,
            )
        } else {
            saved_position
        };
        position.0 = position
            .0
            .clamp(area.x, (area.x + area.width - diameter).max(area.x));
        position.1 = position
            .1
            .clamp(area.y, (area.y + area.height - diameter).max(area.y));
        Some((position, area, scale, diameter))
    }

    pub fn show(&mut self, centered: bool, cx: &mut App) {
        if self.shelf_window.update(cx, |_, _, _| ()).is_err() {
            match Self::create_shelf(&self.state, &self.manager, cx) {
                Ok((shelf, window, hwnd)) => {
                    self.shelf = shelf;
                    self.shelf_window = window;
                    self.shelf_hwnd = hwnd;
                    let state = self.state.clone();
                    let shelf = self.shelf.clone();
                    let window = self.ball_window;
                    self.ball_view.update(cx, |view, cx| {
                        *view = BallView::new(state, shelf, window, cx);
                    });
                }
                Err(error) => { log::error!("reopen file station: {error}"); return; }
            }
        }
        self.state.update(cx, |state, cx| {
            state.file_station_visible = true;
            cx.notify();
        });
        self.shelf.update(cx, |shelf, cx| { shelf.prepare_show(cx); shelf.set_drop_enabled(true); });
        let handle = self.shelf_window;
        let shelf = self.shelf.clone();
        let hwnd = self.shelf_hwnd;
        let anchor = crate::platform::monitor::get_cursor_pos();
        let (width, height) = {
            let state = self.state.read(cx);
            station_size(
                state.settings.file_station_width,
                state.settings.file_station_height,
                anchor,
            )
        };
        self.shelf_show_task = Some(cx.spawn(async move |cx| {
            Timer::after(Duration::from_millis(1)).await;
            if handle.update(cx, |_, _window, _| {
                #[cfg(not(target_os = "windows"))]
                _window.resize(size(px(width), px(height)));
            }).is_err() { return; }
            #[cfg(target_os = "windows")]
            crate::platform::station_ball::show_station(hwnd, width, height, anchor, centered);
            let _ = handle.update(cx, |_, window, cx| {
                window.refresh();
                shelf.update(cx, |shelf, cx| shelf.focus(window, cx));
            });
            Timer::after(Duration::from_millis(16)).await;
            let _ = handle.update(cx, |_, window, _| window.refresh());
        }));
    }

    pub fn accept_drop(&mut self, payload: station_drop::Payload, cx: &mut App) {
        self.shelf.update(cx, |shelf, cx| shelf.accept_drop(payload, cx));
    }

    pub fn release_closed_shelf(&mut self, cx: &mut App) {
        self.shelf_show_task = None;
        self.shelf.update(cx, |shelf, cx| shelf.release_ui_resources(cx));
        self.state.update(cx, |state, cx| {
            state.file_station_visible = false;
            cx.notify();
        });
    }

    #[cfg(target_os = "windows")]
    pub fn shelf_pointer_down(&self, x: i32, y: i32) {
        crate::platform::station_ball::station_pointer_down(self.shelf_hwnd, x, y);
    }

    pub fn owns_shelf(&self, hwnd: isize) -> bool { self.shelf_hwnd == hwnd }

    #[cfg(target_os = "windows")]
    pub fn owns_ball(&self, hwnd: isize) -> bool { self.ball_hwnd == hwnd }

    #[cfg(target_os = "windows")]
    pub fn save_ball_geometry(&mut self, hwnd: isize, x: i32, y: i32, cx: &mut App) {
        if !self.owns_ball(hwnd) { return; }
        self.state.update(cx, |state, _| {
            if (state.settings.file_station_ball_x, state.settings.file_station_ball_y) != (x, y) {
                state.settings.file_station_ball_x = x;
                state.settings.file_station_ball_y = y;
                state.settings.save();
            }
        });
    }

    pub fn poll(&mut self, cx: &mut App) {
        #[cfg(target_os = "windows")]
        {
            use crate::platform::station_ball as native;
            while let Some((command, at)) = native::take_recording() {
                self.state.update(cx, |state, cx| {
                    if command == 1 {
                        state.continuous_copy.start(at);
                    } else {
                        state.continuous_copy.stop(at);
                    }
                    cx.notify();
                });
                refresh_ball(self.ball_window, cx);
            }
            if let Some((x, y)) = native::take_position() {
                self.visible = false;
                self.state.update(cx, |state, _| {
                    state.settings.file_station_ball_x = x;
                    state.settings.file_station_ball_y = y;
                    state.settings.save();
                });
            }
            let enabled = self.state.read(cx).settings.file_station_ball;
            let visible = enabled && !native::foreground_fullscreen();
            let copies = self
                .state
                .update(cx, |state, _| std::mem::take(&mut state.copied_previews));
            if !visible {
                let (recording, queue_visible) = {
                    let state = self.state.read(cx);
                    (state.continuous_copy.recording, state.continuous_copy.visible)
                };
                if recording || queue_visible {
                    let cursor = crate::platform::monitor::get_cursor_pos().unwrap_or((0, 0));
                    let anchor = self.queue_position.map(|(x, y, _, _)| (x, y)).unwrap_or(cursor);
                    if let Some(area) = crate::platform::monitor::get_monitor_work_area(anchor.0, anchor.1) {
                        let scale = crate::platform::monitor::get_scale_factor(anchor.0, anchor.1);
                        let width = (420. * scale).round() as i32;
                        let height = (self.queue_window.update(cx, |_, window, cx| super::copy_queue_view::queue_height(self.state.read(cx), window, cx)).unwrap_or(34.) * scale).ceil() as i32;
                        let x = anchor.0.clamp(area.x, (area.x + area.width - width).max(area.x));
                        let y = anchor.1.clamp(area.y, (area.y + area.height - height).max(area.y));
                        let bounds = (x, y, width, height);
                        if self.queue_position != Some(bounds) {
                            native::place(self.queue_hwnd, x, y, width, height, true);
                            self.queue_position = Some(bounds);
                        }
                        self.queue_view.update(cx, |_, cx| cx.notify());
                    }
                    let copies = copies;
                    if !copies.is_empty() {
                        let toast = self.toast.clone();
                        let _ = self.toast_window.update(cx, |_, window, cx| {
                            toast.update(cx, |toast, cx| {
                                for item in copies { toast.push(item, window, cx); }
                                cx.notify();
                            });
                        });
                        if let Some(area) = crate::platform::monitor::get_monitor_work_area(cursor.0, cursor.1) {
                            let scale: f32 = crate::platform::monitor::get_scale_factor(cursor.0, cursor.1);
                            let width = (300. * scale).round() as i32;
                            let height = (90. * scale).round() as i32;
                            let x = if cursor.0 + width + 12 <= area.x + area.width { cursor.0 + 12 } else { cursor.0 - width - 12 };
                            let x = x.clamp(area.x, (area.x + area.width - width).max(area.x));
                            let y = cursor.1.clamp(area.y, (area.y + area.height - height).max(area.y));
                            native::place(self.toast_hwnd, x, y, width, height, true);
                            self.toast_position = Some((x, y, width, height));
                            self.toast_shown = true;
                        }
                    } else if self.toast_shown {
                        let has_entries = self.toast.update(cx, |toast, cx| {
                            toast.prune(90.);
                            let present = toast.extent().is_some();
                            if !present { cx.notify(); }
                            present
                        });
                        if !has_entries {
                            native::hide(self.toast_hwnd);
                            self.toast_position = None;
                            self.toast_shown = false;
                        }
                    }
                } else if self.queue_position.take().is_some() {
                    native::hide(self.queue_hwnd);
                }
                self.drop_enabled
                    .store(false, std::sync::atomic::Ordering::Relaxed);
                if self.visible || self.toast_shown {
                    native::hide(self.ball_hwnd);
                    native::hide(self.toast_hwnd);
                    self.toast.update(cx, |toast, cx| {
                        toast.entries.clear();
                        cx.notify();
                    });
                }
                self.visible = false;
                self.toast_shown = false;
                self.toast_position = None;
                return;
            }
            let Some((position, area, scale, diameter)) = self.ball_layout(cx) else {
                return;
            };
            if !self.visible {
                let hwnd = self.ball_hwnd;
                cx.spawn(async move |_| {
                    Timer::after(Duration::from_millis(1)).await;
                    native::place(hwnd, position.0, position.1, diameter, diameter, true);
                })
                .detach();
                refresh_ball(self.ball_window, cx);
                self.drop_enabled
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.visible = true;
            } else if let Some(bounds) = native::rect(self.ball_hwnd) {
                let current_width = bounds.right - bounds.left;
                let current_height = bounds.bottom - bounds.top;
                if current_width != diameter || current_height != diameter {
                    native::place(self.ball_hwnd, bounds.left, bounds.top, diameter, diameter, true);
                }
            }
            let queue = &self.state.read(cx).continuous_copy;
            let queue_recording = queue.recording;
            let queue_visible = queue.visible;
            if queue_visible || queue_recording {
                let width = (420. * scale) as i32;
                let height = (self.queue_window.update(cx, |_, window, cx| super::copy_queue_view::queue_height(self.state.read(cx), window, cx)).unwrap_or(34.) * scale).ceil() as i32;
                let x = if position.0 + diameter + 8 + width <= area.x + area.width {
                    position.0 + diameter + 8
                } else {
                    position.0 - width - 8
                };
                let x = x.clamp(area.x, (area.x + area.width - width).max(area.x));
                let y = position
                    .1
                    .clamp(area.y, (area.y + area.height - height).max(area.y));
                if self.queue_position != Some((x, y, width, height)) {
                    let hwnd = self.queue_hwnd;
                    let handle = self.queue_window;
                    cx.spawn(async move |cx| {
                        Timer::after(Duration::from_millis(1)).await;
                        native::place(hwnd, x, y, width, height, true);
                        let _ = handle.update(cx, |_, window, _| window.refresh());
                    })
                    .detach();
                    self.queue_position = Some((x, y, width, height));
                }
                self.queue_view.update(cx, |_, cx| cx.notify());
            } else if self.queue_position.take().is_some() {
                native::hide(self.queue_hwnd);
            }
            if !copies.is_empty() {
                let toast = self.toast.clone();
                let _ = self.toast_window.update(cx, |_, window, cx| {
                    toast.update(cx, |toast, cx| {
                        for item in copies {
                            toast.push(item, window, cx);
                        }
                        cx.notify();
                    });
                });
            }
            let extent = self.toast.update(cx, |toast, cx| {
                if toast.prune(area.height as f32 / scale) {
                    cx.notify();
                }
                toast.extent()
            });
            if let Some((extent, newest_height, bubble_height)) = extent {
                let width = (f32::from(extent.width) * scale).ceil() as i32;
                let height = (f32::from(extent.height) * scale).ceil() as i32;
                let newest_height = (newest_height * scale).ceil() as i32;
                let bubble_height = (bubble_height * scale).ceil() as i32;
                let tail_right = position.0 - width - 4 >= area.x;
                let x = if tail_right {
                    position.0 - width - 4
                } else {
                    position.0 + diameter + 4
                };
                let x = x.clamp(area.x, (area.x + area.width - width).max(area.x));
                // The newest bubble stays centered on the icon. Earlier bubbles
                // grow upward as a new copy is appended underneath them.
                // Keep the bubbles anchored to the icon when the context menu
                // adds extra window height below them.
                let y = (position.1 + (diameter - newest_height) / 2
                    - (bubble_height - newest_height))
                    .clamp(area.y, (area.y + area.height - height).max(area.y));
                self.toast.update(cx, |toast, cx| {
                    if toast.tail_right != tail_right {
                        toast.tail_right = tail_right;
                        cx.notify();
                    }
                });
                if self.toast_position != Some((x, y, width, height)) {
                    self.toast_position = Some((x, y, width, height));
                    let hwnd = self.toast_hwnd;
                    let handle = self.toast_window;
                    cx.spawn(async move |cx| {
                        Timer::after(Duration::from_millis(1)).await;
                        native::place(hwnd, x, y, width, height, true);
                        let _ = handle.update(cx, |_, window, _| window.refresh());
                        native::repaint(hwnd);
                    })
                    .detach();
                }
                self.toast_shown = true;
            } else if self.toast_shown {
                native::hide(self.toast_hwnd);
                self.toast_shown = false;
                self.toast_position = None;
            }
            return;
        }
    }
}
