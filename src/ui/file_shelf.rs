//! Local file/folder cards. No sync backend or transfer-service calls.
use super::{font::fs, theme::ClippiTheme, window_manager::WindowManager};
use crate::platform::station_drop::Payload;
use crate::{
    core::file_shelf::{Card, Kind, Preview, Shelf},
    state::app::AppState,
};
use gpui::{prelude::*, *};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::scroll::ScrollableElement;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

const CARD_WIDTH: f32 = 230.;
const MIN_CARD_WIDTH: f32 = 180.;
const CARD_GAP: f32 = 8.;

fn estimated_card_height(preview: Option<&Preview>, dimensions: Option<(u32, u32)>, card_width: f32) -> f32 {
    let content_height = match preview {
        Some(Preview::Image(_)) => dimensions
            .filter(|(width, _)| *width > 0)
            .map(|(width, height)| height as f32 * (card_width - 18.) / width as f32)
            .unwrap_or(0.),
        Some(Preview::Text(text)) => {
            text.lines()
                .map(|line| {
                    line.chars()
                        .count()
                        .div_ceil((card_width / 7.2).floor().max(20.) as usize)
                        .max(1)
                })
                .sum::<usize>() as f32
                * 14.
        }
        _ => 0.,
    };
    100. + content_height
}

fn arrange_masonry(
    cards: Vec<Card>,
    previews: &HashMap<String, Preview>,
    dimensions: &HashMap<String, (u32, u32)>,
    column_count: usize,
    card_width: f32,
) -> Vec<Vec<Card>> {
    let mut columns = (0..column_count).map(|_| Vec::new()).collect::<Vec<_>>();
    let mut heights = vec![0f32; column_count];
    for card in cards {
        let column = heights
            .iter()
            .enumerate()
            .min_by(|(_, left), (_, right)| left.total_cmp(right))
            .map(|(index, _)| index)
            .unwrap_or(0);
        heights[column] += estimated_card_height(previews.get(&card.id), dimensions.get(&card.id).copied(), card_width) + CARD_GAP;
        columns[column].push(card);
    }
        columns
}

pub struct BallDropAdded;
impl EventEmitter<BallDropAdded> for FileShelf {}

pub struct FileShelf {
    state: Entity<AppState>,
    wm: Entity<WindowManager>,
    input: Entity<InputState>,
    shelf: Shelf,
    path: PathBuf,
    selected: HashSet<String>,
    multi_select: bool,
    drag_consumed: bool,
    selected_kinds: Vec<Kind>,
    card_previews: HashMap<String, Preview>,
    preview_dimensions: HashMap<String, (u32, u32)>,
    image_cache: Entity<RetainAllImageCache>,
    previews_visible: bool,
    error: Option<String>,
    message: String,
    loaded: bool,
    busy: bool,
    drag_start: Option<(String, Point<Pixels>)>,
    _input_subscription: Subscription,
    _job: Option<Task<()>>,
    _preview_job: Option<Task<()>>,
    _drag_job: Option<Task<()>>,
    _open_job: Option<Task<()>>,
    drag_busy: bool,
    pending_drops: std::collections::VecDeque<(Payload, bool)>,
    drop_enabled: Arc<AtomicBool>,
    _drop_task: Task<()>,
    #[cfg(target_os = "windows")]
    _drop_registration: Option<crate::platform::station_drop::Registration>,
}
fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    theme: &ClippiTheme,
) -> Stateful<Div> {
    let hover = theme.btn_hover;
    div()
        .id(id)
        .px(px(9.))
        .py(px(6.))
        .rounded(px(6.))
        .bg(theme.surface)
        .text_color(theme.text_1)
        .text_size(fs(12.))
        .cursor(CursorStyle::PointingHand)
        .hover(move |s| s.bg(hover))
        .child(label.into())
}
impl FileShelf {
    pub fn new(
        state: Entity<AppState>,
        wm: Entity<WindowManager>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let path = crate::core::paths::resolve_data_dir(&state.read(cx).settings.db_path)
            .join("local_file_shelf.json");
        let (shelf, error, loaded) = match Shelf::load(&path) {
            Ok(shelf) => (shelf, None, true),
            Err(error) => (Shelf::default(), Some(error), false),
        };
        let input = cx.new(|cx| InputState::new(window, cx).placeholder("搜索文件名、目录或路径"));
        let subscription = cx.subscribe(&input, |_, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let (sender, receiver) = async_channel::unbounded();
        let drop_enabled = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "windows")]
        let registration = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match window.window_handle().ok().map(|h| h.as_raw()) {
                Some(RawWindowHandle::Win32(h)) => crate::platform::station_drop::install(
                    h.hwnd.get(),
                    sender,
                    drop_enabled.clone(),
                )
                .ok(),
                _ => None,
            }
        };
        #[cfg(not(target_os = "windows"))]
        drop(sender);
        let drop_task = cx.spawn(async move |weak, cx| {
            while let Ok(payload) = receiver.recv().await {
                if weak.update(cx, |this, cx| this.queue_drop(payload, false, cx)).is_err() { break; }
            }
        });
        let cleanup_job = if loaded {
            let index = path.clone();
            let keep_alive = cx.entity();
            Some(cx.spawn(async move |weak, cx| {
                let _keep_alive = keep_alive;
                let result = cx
                    .background_spawn(
                        async move { crate::core::file_shelf::cleanup_generated(&index) },
                    )
                    .await;
                let _ = weak.update(cx, |this, cx| {
                    this.busy = false;
                let shelf_view = cx.entity();
                cx.defer(move |cx| shelf_view.update(cx, |view, cx| view.process_drop_queue(cx)));
                    if let Err(error) = result {
                        this.error = Some(error);
                    }
                    cx.notify();
                });
            }))
        } else {
            None
        };
        let mut this = Self {
            state,
            wm,
            input,
            shelf,
            path,
            selected: HashSet::new(),
            multi_select: false,
            drag_consumed: false,
            selected_kinds: Vec::new(),
            card_previews: HashMap::new(),
            preview_dimensions: HashMap::new(),
            image_cache: RetainAllImageCache::new(cx),
            previews_visible: false,
            error,
            loaded,
            busy: loaded,
            message: "移除卡片会清理生成文件，原文件保留。".into(),
            drag_start: None,
            _input_subscription: subscription,
            _job: cleanup_job,
            _preview_job: None,
            _drag_job: None,
            _open_job: None,
            drag_busy: false,
            pending_drops: std::collections::VecDeque::new(),
            drop_enabled,
            _drop_task: drop_task,
            #[cfg(target_os = "windows")]
            _drop_registration: registration,
        };
        if loaded {
            this.load_card_previews(cx);
        }
        this
    }
    pub fn accept_drop(&mut self, payload: Payload, cx: &mut Context<Self>) {
        self.queue_drop(payload, true, cx);
    }
    fn queue_drop(&mut self, payload: Payload, feedback: bool, cx: &mut Context<Self>) {
        self.pending_drops.push_back((payload, feedback));
        self.process_drop_queue(cx);
    }
    fn process_drop_queue(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.loaded { return; }
        if let Some((payload, feedback)) = self.pending_drops.pop_front() {
            match payload {
                Payload::Paths(paths) => self.add_paths(paths, feedback, cx),
                Payload::Text(text) => self.add_text(text, feedback, cx),
            }
        }
    }
    pub fn add_clipboard_item(
        &mut self,
        item: &crate::core::types::ClipboardItem,
        cx: &mut Context<Self>,
    ) {
        use crate::core::types::ContentType;
        let payload = match item.content_type {
            ContentType::File => {
                let data = crate::core::types::FileData::from_json(&item.file_data);
                Payload::Paths(
                    data.files
                        .into_iter()
                        .map(|file| PathBuf::from(file.path))
                        .collect(),
                )
            }
            ContentType::Image if !item.image_path.is_empty() => {
                Payload::Paths(vec![PathBuf::from(&item.image_path)])
            }
            ContentType::PlainText | ContentType::RichText => Payload::Text(item.full_text.clone()),
            _ => return,
        };
        self.accept_drop(payload, cx);
    }
    fn play_added_sound(&self, cx: &App) {
        let settings = &self.state.read(cx).settings;
        if settings.copy_sound_enabled {
            crate::services::copy_sound::play_copy_sound(&settings.copy_sound_file);
        }
    }
    fn cache(&self) -> PathBuf {
        self.path.parent().unwrap().join("file_shelf_previews")
    }
    fn load_card_previews(&mut self, cx: &mut Context<Self>) {
        if !self.previews_visible { return; }
        let cards = self.shelf.cards.clone();
        let cache = self.cache();
        self._preview_job = Some(cx.spawn(async move |weak, cx| {
            let (previews, dimensions) = cx
                .background_spawn(async move {
                    let previews = cards
                        .into_iter()
                        .filter_map(|card| {
                            crate::core::file_shelf::preview(&card, &cache)
                                .ok()
                                .map(|preview| (card.id, preview))
                        })
                        .collect::<HashMap<_, _>>();
                    let dimensions = previews.iter().filter_map(|(id, preview)| {
                        if let Preview::Image(path) = preview {
                            image::image_dimensions(path).ok().map(|size| (id.clone(), size))
                        } else { None }
                    }).collect();
                    (previews, dimensions)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.card_previews = previews;
                this.preview_dimensions = dimensions;
                cx.notify();
            });
        }));
    }
    pub fn set_drop_enabled(&self, enabled: bool) {
        self.drop_enabled.store(enabled, Ordering::Relaxed);
    }
    fn add_text(&mut self, text: String, ball_feedback: bool, cx: &mut Context<Self>) {
        if !self.loaded || self.busy {
            return;
        }
        self.busy = true;
        let mut shelf = self.shelf.clone();
        let directory = self.path.parent().unwrap().join("file_shelf_texts");
        let keep_alive = cx.entity();
        self._job = Some(cx.spawn(async move |weak, cx| {
            let _keep_alive = keep_alive;
            let (shelf, result) = cx
                .background_spawn(async move {
                    let result = shelf.add_text(&text, &directory);
                    (shelf, result)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.busy = false;
                let shelf_view = cx.entity();
                cx.defer(move |cx| shelf_view.update(cx, |view, cx| view.process_drop_queue(cx)));
                match result {
                    Ok(added) => {
                        this.shelf = shelf;
                        this.persist();
                        this.load_card_previews(cx);
                        if added && this.error.is_none() {
                            this.play_added_sound(cx);
                            if ball_feedback { cx.emit(BallDropAdded); }
                        }
                        this.message = if added {
                            "文本已保存为本地卡片"
                        } else {
                            "此文本已在中转站中"
                        }
                        .into();
                    }
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
    pub fn prepare_show(&mut self, cx: &mut Context<Self>) {
        if !self.previews_visible {
            self.previews_visible = true;
            self.load_card_previews(cx);
        }
    }
    pub fn release_ui_resources(&mut self, cx: &mut Context<Self>) {
        self.previews_visible = false;
        self.set_drop_enabled(false);
        self._preview_job = None;
        self.card_previews = HashMap::new();
        self.preview_dimensions = HashMap::new();
        self.image_cache = RetainAllImageCache::new(cx);
        self.drag_start = None;
    }
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }
    fn hide_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.release_ui_resources(cx);
        self.state.update(cx, |state, cx| {
            state.file_station_visible = false;
            cx.notify();
        });
        window.remove_window();
    }

    fn persist(&mut self) {
        if !self.loaded {
            return;
        }
        match self.shelf.save(&self.path) {
            Ok(()) => self.error = None,
            Err(e) => self.error = Some(e),
        }
    }
    fn remove_card(&mut self, id: String, cx: &mut Context<Self>) {
        self.remove_cards(vec![id], cx);
    }
    fn remove_cards(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        if self.busy || !self.loaded {
            return;
        }
        self.busy = true;
        let mut shelf = self.shelf.clone();
        let index = self.path.clone();
        let keep_alive = cx.entity();
        self._job = Some(cx.spawn(async move |weak, cx| {
            let _keep_alive = keep_alive;
            let removed: HashSet<_> = ids.iter().cloned().collect();
            let (shelf, saved, cleaned) = cx
                .background_spawn(async move {
                    shelf.remove_many(&removed);
                    let saved = shelf.save(&index);
                    let cleaned = if saved.is_ok() {
                        crate::core::file_shelf::cleanup_generated(&index)
                    } else {
                        Ok(0)
                    };
                    (shelf, saved, cleaned)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.busy = false;
                let shelf_view = cx.entity();
                cx.defer(move |cx| shelf_view.update(cx, |view, cx| view.process_drop_queue(cx)));
                match saved {
                    Err(error) => this.error = Some(error),
                    Ok(()) => {
                        this.shelf = shelf;
                        for id in &ids {
                            this.card_previews.remove(id);
                            this.preview_dimensions.remove(id);
                            this.selected.remove(id);
                        }
                        this.message = "已移除卡片".into();
                        this.error = cleaned
                            .err()
                            .map(|error| format!("卡片已移除，缓存清理失败：{error}"));
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
    fn clear_cards(&mut self, cx: &mut Context<Self>) {
        if self.busy || !self.loaded {
            return;
        }
        let empty = Shelf::default();
        if let Err(error) = empty.save(&self.path) {
            self.error = Some(error);
            cx.notify();
            return;
        }
        self.shelf = empty;
        self.card_previews.clear();
        self.preview_dimensions.clear();
        self.selected.clear();
        self.message = "已清空中转站".into();
        self.error = crate::core::file_shelf::cleanup_generated(&self.path).err();
        cx.notify();
    }

    fn choose(&mut self, folder: bool, cx: &mut Context<Self>) {
        if self.busy || !self.loaded {
            return;
        }
        self.busy = true;
        let guard = self.wm.read(cx).suspend_auto_hide_for_dialog();
        cx.notify();
        let keep_alive = cx.entity();
        self._job = Some(cx.spawn(async move |weak, cx| {
            let _keep_alive = keep_alive;
            let paths = if folder {
                rfd::AsyncFileDialog::new()
                    .set_title("添加常用文件夹")
                    .pick_folders()
                    .await
            } else {
                rfd::AsyncFileDialog::new()
                    .set_title("添加文件卡片")
                    .pick_files()
                    .await
            };
            drop(guard);
            let paths = paths
                .unwrap_or_default()
                .into_iter()
                .map(|p| p.path().to_path_buf())
                .collect();
            let _ = weak.update(cx, |this, cx| {
                this.busy = false;
                let shelf_view = cx.entity();
                cx.defer(move |cx| shelf_view.update(cx, |view, cx| view.process_drop_queue(cx)));
                this.add_paths(paths, false, cx);
            });
        }));
    }
    fn add_paths(&mut self, paths: Vec<PathBuf>, ball_feedback: bool, cx: &mut Context<Self>) {
        if paths.is_empty() || !self.loaded || self.busy {
            return;
        }
        self.busy = true;
        let mut shelf = self.shelf.clone();
        let keep_alive = cx.entity();
        self._job = Some(cx.spawn(async move |weak, cx| {
            let _keep_alive = keep_alive;
            let (shelf, count, errors) = cx
                .background_spawn(async move {
                    let (count, errors) = shelf.add(&paths);
                    (shelf, count, errors)
                })
                .await;
            let _ = weak.update(cx, |this, cx| {
                this.shelf = shelf;
                this.busy = false;
                let shelf_view = cx.entity();
                cx.defer(move |cx| shelf_view.update(cx, |view, cx| view.process_drop_queue(cx)));
                this.message = format!("已添加 {count} 张卡片（重复路径自动忽略）");
                this.persist();
                this.load_card_previews(cx);
                if count > 0 && this.error.is_none() {
                    this.play_added_sound(cx);
                    if ball_feedback { cx.emit(BallDropAdded); }
                }
                if !errors.is_empty() {
                    this.error = Some(errors.join("\n"));
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
    fn visible_cards(&self, cx: &App) -> Vec<Card> {
        let query = self.input.read(cx).value().to_lowercase();
        let mut cards = self.shelf.cards.iter()
            .filter(|card| self.selected_kinds.is_empty() || self.selected_kinds.contains(&card.kind))
            .filter(|card| query.is_empty() || format!("{} {} {}", card.name, card.path.display(), card.kind.label()).to_lowercase().contains(&query))
            .cloned().collect::<Vec<_>>();
        cards.sort_by_key(|card| !card.pinned);
        cards
    }
    fn select(&mut self, id: &str, additive: bool, cx: &mut Context<Self>) {
        if additive || self.multi_select {
            if !self.selected.remove(id) { self.selected.insert(id.to_string()); }
        } else {
            self.selected.clear();
            self.selected.insert(id.to_string());
        }
        cx.notify();
    }
    fn open(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        // ShellExecute can pump Windows messages. Keep it out of a GPUI entity
        // update, otherwise native focus callbacks can re-enter AppCell.
        let guard = self.wm.read(cx).suspend_auto_hide_for_dialog();
        self._open_job = Some(cx.spawn(async move |weak, cx| {
            let result = cx
                .background_spawn(async move {
                    std::thread::spawn(move || crate::platform::file_shelf::open(&path))
                        .join()
                        .unwrap_or_else(|_| Err("打开失败".into()))
                })
                .await;
            drop(guard);
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => this.message = "已打开".into(),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
    fn begin_drag(
        &mut self,
        card: Card,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag_busy {
            return;
        }
        let mut hwnd = 0;
        #[cfg(target_os = "windows")]
        {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            if let Ok(handle) = HasWindowHandle::window_handle(window) {
                if let RawWindowHandle::Win32(handle) = handle.as_raw() {
                    hwnd = handle.hwnd.get();
                }
            }
        }
        if !self.selected.contains(&card.id) {
            self.selected.clear();
            self.selected.insert(card.id.clone());
        }
        let paths = self.shelf.cards.iter().filter(|entry| self.selected.contains(&entry.id))
            .map(|entry| entry.path.clone()).collect::<Vec<_>>();
        let text = paths.len() == 1 && card.kind == Kind::Text;
        let receiver = match crate::platform::file_shelf::queue_drag(hwnd, paths, text) {
            Ok(receiver) => receiver,
            Err(error) => {
                self.error = Some(error);
                cx.notify();
                return;
            }
        };
        self.drag_busy = true;
        self.drag_consumed = true;
        self._drag_job = Some(cx.spawn(async move |weak, cx| {
            let result = receiver.recv().await.unwrap_or_else(|_| Err("系统文件拖拽已中断".into()));
            let _ = weak.update(cx, |this, cx| {
                this.drag_busy = false;
                if let Err(e) = result {
                    this.error = Some(e);
                }
                cx.notify();
            });
        }));
    }
    #[allow(dead_code)] // Retained for a future in-app media preview action.
    fn play(&mut self, card: Card, cx: &mut Context<Self>) {
        let cache = self.cache();
        let guard = self.wm.read(cx).suspend_auto_hide_for_dialog();
        self._open_job = Some(cx.spawn(async move |weak, cx| {
            let result = cx
                .background_spawn(async move {
                    std::thread::spawn(move || {
                        crate::core::file_shelf::media_preview(&card, &cache)
                            .and_then(|p| crate::platform::file_shelf::open(&p))
                    })
                    .join()
                    .unwrap_or_else(|_| Err("媒体预览启动失败".into()))
                })
                .await;
            drop(guard);
            let _ = weak.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.message = "已打开本地媒体预览；不支持的编码请使用默认程序打开".into()
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }
}
impl Render for FileShelf {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = ClippiTheme::from_settings(&self.state.read(cx).settings, None);
        let cards = self.visible_cards(cx);
        let available_width = (f32::from(window.viewport_size().width) - 40.)
            .max(MIN_CARD_WIDTH * 2. + CARD_GAP);
        let max_columns = ((available_width + CARD_GAP) / (MIN_CARD_WIDTH + CARD_GAP))
            .floor()
            .max(1.) as usize;
        let target_columns = ((available_width + CARD_GAP) / (CARD_WIDTH + CARD_GAP))
            .round()
            .max(2.) as usize;
        let column_count = target_columns.min(max_columns).max(2);
        let card_width = ((available_width - CARD_GAP * (column_count - 1) as f32)
            / column_count as f32)
            .min(CARD_WIDTH);
        let columns = arrange_masonry(cards, &self.card_previews, &self.preview_dimensions, column_count, card_width);
        div()
            .id("local-file-shelf")
            .size_full()
            .flex()
            .flex_col()
            .gap(px(10.))
            .p(px(12.))
            .bg(theme.bg)
            .text_color(theme.text_1)
            .text_size(fs(12.))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if !event.dragging() { this.drag_start = None; return; }
                let Some((id, start)) = this.drag_start.as_ref() else { return; };
                if (event.position.x - start.x).abs() <= px(6.) && (event.position.y - start.y).abs() <= px(6.) { return; }
                let card = this.shelf.cards.iter().find(|card| &card.id == id).cloned();
                this.drag_start = None;
                if let Some(card) = card { this.begin_drag(card, window, cx); cx.stop_propagation(); }
            }))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_paths(paths.paths().to_vec(), false, cx);
                cx.stop_propagation();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(
                                div()
                                    .text_size(fs(16.))
                                    .font_weight(FontWeight::BOLD)
                                    .child("文件中转站"),
                            )
                            .child(
                                div()
                                    .text_color(theme.text_2)
                                    .text_size(fs(11.))
                                    .child("本地资料卡片 · 无需后端"),
                            )
                            .window_control_area(WindowControlArea::Drag),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.))
                            .child(
                                button("shelf-add-files", "添加文件", &theme)
                                    .on_click(cx.listener(|this, _, _, cx| this.choose(false, cx))),
                            )
                            .child(
                                button("shelf-add-folders", "添加文件夹", &theme)
                                    .on_click(cx.listener(|this, _, _, cx| this.choose(true, cx))),
                            )
                            .child(button("shelf-clear", "清空", &theme).on_click(
                                cx.listener(|this, _, _, cx| this.clear_cards(cx)),
                            ))
                            .child(button("shelf-close", "关闭", &theme).on_click(
                                cx.listener(|this, _, window, cx| this.hide_window(window, cx)),
                            )),
                    ),
            )
            .child(Input::new(&self.input))
            .child(div().flex().flex_wrap().items_center().gap(px(6.))
                .child(button("shelf-multi-select", if self.multi_select { "退出多选" } else { "多选" }, &theme)
                    .when(self.multi_select, |view| view.bg(theme.accent_soft))
                    .on_click(cx.listener(|this, _, _, cx| { this.multi_select = !this.multi_select; cx.notify(); })))
                .child(button("shelf-select-all", "全选", &theme).on_click(cx.listener(|this, _, _, cx| {
                    this.selected = this.visible_cards(cx).into_iter().map(|card| card.id).collect();
                    this.multi_select = true;
                    cx.notify();
                })))
                .when(!self.selected.is_empty(), |row| row
                    .child(button("shelf-unselect", "取消选择", &theme).on_click(cx.listener(|this, _, _, cx| { this.selected.clear(); cx.notify(); })))
                    .child(button("shelf-remove-selected", "移除选中", &theme).on_click(cx.listener(|this, _, _, cx| {
                        this.remove_cards(this.selected.iter().cloned().collect(), cx);
                    })))
                    .child(div().text_color(theme.text_2).child(format!("已选 {} 项 · 可一起拖出", self.selected.len())))))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(5.))
                    .child(
                        button("station-all-types", "全部", &theme).on_click(cx.listener(
                            |this, _, _, cx| {
                                this.selected_kinds.clear();
                                cx.notify();
                            },
                        )),
                    )
                    .children(
                        [
                            Kind::Text,
                            Kind::Folder,
                            Kind::Document,
                            Kind::Image,
                            Kind::Audio,
                            Kind::Video,
                            Kind::Other,
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(i, kind)| {
                            let active = self.selected_kinds.is_empty()
                                || self.selected_kinds.contains(&kind);
                            button(("station-kind", i), kind.label(), &theme)
                                .when(active, |button| {
                                    button.bg(theme.accent_soft).text_color(theme.accent)
                                })
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(i) =
                                        this.selected_kinds.iter().position(|k| *k == kind)
                                    {
                                        this.selected_kinds.remove(i);
                                    } else {
                                        this.selected_kinds.push(kind);
                                    }
                                    cx.notify();
                                }))
                        }),
                    ),
            )
            .when_some(self.error.clone(), |view, error| {
                view.child(div().text_color(theme.danger).child(error))
            })
            .child(
                div().id("shelf-scroll-viewport").w_full().flex().flex_col().flex_1().min_h(px(0.)).overflow_y_scroll().child(
                    div()
                        .id("shelf-card-scroll")
                        .w_full()
                        .relative()
                        .flex().flex_row().items_start().gap(px(CARD_GAP)).flex_shrink_0()
                        .when(columns.iter().all(Vec::is_empty), |view| {
                            view.child(div().p(px(18.)).text_color(theme.text_2).child(
                                if self.shelf.cards.is_empty() {
                                    ""
                                } else {
                                    "没有匹配的卡片"
                                },
                            ))
                        })
                        .children(
                            columns
                                .into_iter()
                                .enumerate()
                                .map(|(column_index, cards)| {
                                    div()
                                        .id(("shelf-column", column_index))
                                        .flex_none()
                                        .w(px(card_width))
                                        .flex()
                                        .flex_col()
                                        .gap(px(CARD_GAP))
                                        .children(cards.into_iter().map(|card| {
                                            let active = self.selected.contains(&card.id);
                                            let for_select = card.id.clone();
                                            let for_open = card.path.clone();
                                            let parent_path =
                                                card.path.parent().map(|path| path.to_path_buf());
                                            let for_pin = card.id.clone();
                                            let for_remove = card.id.clone();
                                            let for_down = card.id.clone();
                                            let card_preview = self.card_previews.get(&card.id);
                                            div()
                                .id(SharedString::from(format!("shelf-card-{}", card.id)))
                                .w_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .gap(px(5.))
                                .p(px(8.))
                                .rounded(px(8.))
                                .border(px(2.))
                                .border_color(if active { theme.accent } else { theme.text_3 })
                                .bg(if active {
                                    theme.accent_soft
                                } else {
                                    theme.surface
                                })
                                .cursor(CursorStyle::PointingHand)
                                .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                                    if this.drag_consumed { return; }
                                    if event.click_count() >= 2 && !this.multi_select && !event.modifiers().control {
                                        this.open(for_open.clone(), cx);
                                    } else {
                                        this.select(&for_select, event.modifiers().control, cx);
                                    }
                                }))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, event: &MouseDownEvent, _, _| {
                                        this.drag_consumed = false;
                                        this.drag_start = Some((for_down.clone(), event.position));
                                    }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.))
                                        .child(super::file_visual::icon(
                                            &card.path, card.kind, &theme, 28.,
                                        ))
                                        .child(
                                            div()
                                                .flex_1()
                                                .min_w(px(0.))
                                                .overflow_hidden()
                                                .font_weight(FontWeight::BOLD)
                                                .truncate()
                                                .child(format!(
                                                    "{}{}",
                                                    if card.pinned { "★ " } else { "" },
                                                    card.name
                                                )),
                                        ),
                                )
                                .when_some(
                                    card_preview.and_then(|preview| match preview {
                                        Preview::Image(path) => Some(path.clone()),
                                        _ => None,
                                    }),
                                    |view, path| {
                                        view.child(
                                            img(path)
                                                .image_cache(&self.image_cache)
                                                .w_full()
                                                .object_fit(ObjectFit::Contain),
                                        )
                                    },
                                )
                                .when_some(
                                    card_preview.and_then(|preview| match preview {
                                        Preview::Text(text) => Some(text.clone()),
                                        _ => None,
                                    }),
                                    |view, text| {
                                        view.child(
                                            div()
                                                .w_full()
                                                .text_size(fs(11.))
                                                .text_color(theme.text_1)
                                                .child(text),
                                        )
                                    },
                                )
                                .child(
                                    div()
                                        .flex()
                                        .flex_nowrap()
                                        .gap(px(4.))
                                        .items_center()
                                        .justify_center()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_nowrap()
                                                .gap(px(3.))
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    button(
                                                        SharedString::from(format!(
                                                            "pin-{}",
                                                            card.id
                                                        )),
                                                        if card.pinned {
                                                            "取消置顶"
                                                        } else {
                                                            "置顶"
                                                        },
                                                        &theme,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        if this.busy {
                                                            return;
                                                        }
                                                        if let Some(c) = this
                                                            .shelf
                                                            .cards
                                                            .iter_mut()
                                                            .find(|c| c.id == for_pin)
                                                        {
                                                            c.pinned = !c.pinned;
                                                        }
                                                        this.persist();
                                                        cx.notify();
                                                    })),
                                                )
                                                .when_some(parent_path, |row, parent| {
                                                    row.child(
                                                        button(
                                                            SharedString::from(format!(
                                                                "location-{}",
                                                                card.id
                                                            )),
                                                            "所在目录",
                                                            &theme,
                                                        )
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.open(parent.clone(), cx);
                                                            },
                                                        )),
                                                    )
                                                })
                                                .child(
                                                    button(
                                                        SharedString::from(format!(
                                                            "remove-{}",
                                                            card.id
                                                        )),
                                                        "移除卡片",
                                                        &theme,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.remove_card(for_remove.clone(), cx);
                                                    })),
                                                ),
                                        ),
                                )
                                        }))
                                }),
                        )
                        ,
                ).overflow_y_scrollbar(),
            )
            .child(
                div()
                    .text_color(theme.text_2)
                    .text_size(fs(10.))
                    .child(format!(
                        "{} 张卡片 · {}",
                        self.shelf.cards.len(),
                        self.message
                    )),
            )
    }
}
