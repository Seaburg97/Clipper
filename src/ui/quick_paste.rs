//! Quick paste popup — compact, non-focus clipboard candidate list.

use crate::ui::font::fs;
use std::time::Duration;

use gpui::prelude::*;
use gpui::*;
use gpui::{InteractiveElement, StatefulInteractiveElement};

use super::components::reorder::{self, ReorderDrag, ReorderKey};
use super::rich_preview;
use super::search_highlight;
use crate::core::color::detect_color;
use crate::core::secret::sensitive_preview_to_text_with_types;
use crate::core::settings::{FavoritesSort, FAVORITES_MIN_HEIGHT, FAVORITES_MIN_WIDTH};
use crate::core::types::{
    format_relative_time, path_is_native, url_domain, url_path, url_site_name, ClipboardItem,
    ContentType, DisplayKind, FileData, RichData,
};
use crate::services::favicon::favicon_cache_path;
use crate::state::app::AppState;
use crate::ui::clipboard_card::image_preview_path;
use crate::ui::theme::ClippiTheme;

const VISIBLE_ROWS: usize = 5;
const ROW_HEIGHT: f32 = 44.0;
pub const QUICK_WINDOW_WIDTH: f32 = 430.0;
// Dynamic height is computed by calc_quick_window_height().

const TYPE_BAR_HEIGHT: f32 = 30.0;
const FAVORITES_TITLE_HEIGHT: f32 = 24.0;
/// Width of the favorites filter button (icon is ~14px, 3px padding each side).
/// Gap between the type filter area and the favorites button.

pub const QUICK_WINDOW_CORNER_RADIUS: f32 = 8.0;
const HORIZONTAL_PADDING: f32 = 10.0;
const LIST_INSET: f32 = 4.0;
/// Bottom hint bar. Tall enough to hold the search field on the right.
const HINT_BAR_HEIGHT: f32 = 34.0;
/// Search field inside the hint bar. Fixed width so the hints on the left can
/// never squeeze it out of the row.
const QUICK_SEARCH_WIDTH: f32 = 158.0;
const QUICK_SEARCH_HEIGHT: f32 = 22.0;
/// 光标闪烁半周期（可见 ↔ 不可见），接近 Windows 文本光标的默认节奏。
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// 搜索命中预览的裁剪预算：行内最多保留这么多字符。
///
/// 行宽只有一条，命中点必须落在前 ~40 个字符里才看得见，所以先按「命中点前 N
/// 字，再加窗口总长」把预览裁到命中点附近，再交给主列表同一套高亮渲染器。主列表
/// 卡片那套 300 字预览在快速窗口里会把命中点推到行外。
const QUICK_HIGHLIGHT_CHARS: usize = 64;
/// 正文命中点前保留的字符数：给命中处留一点上下文。
const QUICK_HIGHLIGHT_LEADING_CHARS: usize = 12;
/// 副标题（完整路径 / 网址）与主列表一致，命中点前只留 3 个字。
const QUICK_HIGHLIGHT_SUBTITLE_LEADING_CHARS: usize = 3;

/// 按快速窗口规则判定单个条目是否可用。
///
/// 判定规则与快速窗口现有语义一致：
/// - 非图片/文件条目直接保留，不解析 `RichData`；
/// - 带 `remote_host` 的远程图片/文件不做本地路径存在性检查；
/// - 本地图片在 `image_path` 非空时检查路径存在性；
/// - 本地单文件条目检查源路径存在性，多文件条目保留；
/// - 空 `image_path`、空/无法解析的 `file_data` 保留。
///
/// `path_exists` 为依赖注入：生产代码传 `std::path::Path::exists`，
/// 单元测试传可控闭包，使核心逻辑不依赖真实文件系统。
fn is_quick_item_available<F>(item: &ClipboardItem, path_exists: F) -> bool
where
    F: Fn(&std::path::Path) -> bool,
{
    let is_image = item.content_type == ContentType::Image;
    let is_file = item.content_type == ContentType::File;
    if !is_image && !is_file {
        return true;
    }
    // 仅图片/文件条目解析一次 RichData 判断远程来源。
    let is_remote = RichData::from_json(&item.rich_data).remote_host.is_some();
    if is_remote {
        return true;
    }
    if is_image {
        if item.image_path.is_empty() {
            return true;
        }
        return path_exists(std::path::Path::new(&item.image_path));
    }
    let fd = FileData::from_json(&item.file_data);
    // 只过滤单文件条目；多文件条目保持现状。
    if fd.files.len() == 1 {
        if let Some(fi) = fd.files.first() {
            return path_exists(std::path::Path::new(&fi.path));
        }
    }
    true
}

/// 按快速窗口规则返回可用条目在 `items` 中的源下标（保持原始顺序）。
fn collect_quick_item_indices<F>(items: &[ClipboardItem], path_exists: F) -> Vec<usize>
where
    F: Fn(&std::path::Path) -> bool,
{
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| is_quick_item_available(item, &path_exists))
        .map(|(index, _)| index)
        .collect()
}

/// 复验目标条目 ID 在 `items` 中仍存在且按快速窗口规则可用。
/// 粘贴入口在发送事件前调用：目标失效时由调用方刷新画面而非粘贴。
fn quick_item_available_by_id<F>(items: &[ClipboardItem], item_id: i64, path_exists: F) -> bool
where
    F: Fn(&std::path::Path) -> bool,
{
    items
        .iter()
        .find(|item| item.id == item_id)
        .map(|item| is_quick_item_available(item, path_exists))
        .unwrap_or(false)
}

/// 将选中/视口位置归一化到当前可用序列内，返回 `(selected_index, first_visible)`。
///
/// - 可用数量为 0 时返回 `(0, 0)`；
/// - 选中下标越界时收缩到最后一个有效条目；
/// - 视口起点越界时收缩到最后一个有效页面起点；
/// - 最后调整视口起点，保证选中项处于 `[first_visible, first_visible + VISIBLE_ROWS)`。
fn normalize_quick_selection_for_rows(
    selected_index: usize,
    first_visible: usize,
    available_count: usize,
    rows: usize,
) -> (usize, usize) {
    let rows = rows.max(1);
    if available_count == 0 {
        return (0, 0);
    }
    let selected = selected_index.min(available_count - 1);
    let last_page_start = ((available_count - 1) / rows) * rows;
    let mut first = first_visible.min(last_page_start);
    if selected < first {
        first = selected;
    } else if selected >= first + rows {
        first = selected + 1 - rows;
    }
    (selected, first)
}

#[cfg(test)]
fn normalize_quick_selection(selected: usize, first: usize, count: usize) -> (usize, usize) {
    normalize_quick_selection_for_rows(selected, first, count, VISIBLE_ROWS)
}

/// 从画面快照中解析选中条目 ID。快照元素为 `(源下标, 稳定 ID)`，交互一律用 ID：
/// `state.items` 在渲染后重载/重排时，源下标会指向其他条目，而 ID 始终指向同一条目。
fn snapshot_selected_id(snapshot: &[(usize, i64)], selected_index: usize) -> Option<i64> {
    snapshot.get(selected_index).map(|&(_, id)| id)
}

/// 计算条目支持的高级粘贴模式，返回 `(模式列表, 当前模式下标, 当前模式)`。
/// 无高级模式的条目（文本、链接等）返回 `None`。
/// 提取为纯函数使模式计算可单测；默认图片模式由设置注入。
fn compute_alt_modes(
    item: &ClipboardItem,
    image_alt_mode: &str,
) -> Option<(Vec<String>, usize, String)> {
    let is_image = item.content_type == ContentType::Image;
    let is_file = item.content_type == ContentType::File && !item.file_data.is_empty();
    let is_color = item.meta_type == "color";
    if is_image {
        let modes = vec!["bitmap".to_string(), "path".to_string(), "ocr".to_string()];
        let index = modes.iter().position(|m| m == image_alt_mode).unwrap_or(0);
        let mode = modes[index].clone();
        Some((modes, index, mode))
    } else if is_file {
        Some((vec!["file_path".to_string()], 0, "file_path".to_string()))
    } else if is_color {
        let current_is_hex = detect_color(&item.full_text)
            .map(|_c| {
                item.full_text.starts_with('#')
                    || (item.full_text.len() == 6
                        && item.full_text.chars().all(|ch| ch.is_ascii_hexdigit()))
            })
            .unwrap_or(false);
        if current_is_hex {
            Some((vec!["rgb".to_string()], 0, "rgb".to_string()))
        } else {
            Some((vec!["hex".to_string()], 0, "hex".to_string()))
        }
    } else {
        None
    }
}

/// Keep the menu order the same regardless of the item's favorite state.
fn compute_advanced_actions(item: &ClipboardItem, image_alt_mode: &str) -> (Vec<String>, usize) {
    let (mut modes, default_index, _) = compute_alt_modes(item, image_alt_mode)
        .unwrap_or_else(|| (vec!["default".to_string()], 0, "default".to_string()));
    modes.push("favorite".to_string());
    (modes, default_index)
}

/// Resolve a stable item after a refresh that may reorder or remove rows.
fn selected_index_after_refresh(
    snapshot: &[(usize, i64)],
    previous_id: i64,
    fallback: usize,
) -> usize {
    snapshot
        .iter()
        .position(|(_, id)| *id == previous_id)
        .unwrap_or_else(|| fallback.min(snapshot.len().saturating_sub(1)))
}

/// Only image paste formats are saved as the default across menu sessions.
fn remembered_image_paste_mode(mode: &str) -> Option<&str> {
    match mode {
        "bitmap" | "path" | "ocr" => Some(mode),
        _ => None,
    }
}

/// Calculate the quick window height based on visible bars.
/// Used by window_manager for positioning and main.rs for initial window size.
fn quick_bars_height() -> f32 {
    FAVORITES_TITLE_HEIGHT + TYPE_BAR_HEIGHT + 1.
}
pub fn calc_quick_window_height() -> f32 {
    VISIBLE_ROWS as f32 * ROW_HEIGHT + LIST_INSET * 2. + quick_bars_height() + HINT_BAR_HEIGHT
}

pub fn quick_window_size(state: &AppState) -> (f32, f32) {
    let cursor = crate::platform::monitor::get_cursor_pos().unwrap_or((0, 0));
    let area = crate::platform::monitor::get_work_area_logical_size(cursor.0, cursor.1);
    (
        crate::core::frontend::resolve_saved_dimension(
            state.settings.favorites_width,
            QUICK_WINDOW_WIDTH,
            area.map(|size| size.0),
            FAVORITES_MIN_WIDTH,
            f32::MAX,
        ),
        crate::core::frontend::resolve_saved_dimension(
            state.settings.favorites_height,
            calc_quick_window_height(),
            area.map(|size| size.1),
            FAVORITES_MIN_HEIGHT,
            f32::MAX,
        ),
    )
}

/// (slot, id, is_favorite, icon, color_swatch, preview_text, preview_subtitle, note, relative_time, preview_img_path, favicon_path, file_icon_path, path_color, styled_first_line)
type RowData = (
    usize,
    i64,
    bool,
    &'static str,
    Option<Rgba>,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<Rgba>,
    Option<Vec<rich_preview::StyledHtmlSpan>>,
);

pub enum QuickPasteEvent {
    Paste(i64),
    Editor(super::favorites_dialog::Mode),
    #[cfg(target_os = "windows")]
    CaptureUrl,
    Open(i64),
    PastePlain(i64),       // Shift+click → force plain text
    PasteAlt(i64, String), // context-menu action
    AddToStation(i64),
}

pub struct QuickPasteView {
    state: Entity<AppState>,
    pub dialog_open: bool,
    context: Option<(FavoriteContext, Point<Pixels>)>,
    active_type: Option<String>,
    importing: bool,
    status: String,
    _import_job: Option<Task<()>>,
    _drop_task: Task<()>,
    pending_drops: std::collections::VecDeque<crate::platform::station_drop::Payload>,
    drop_enabled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    #[cfg(target_os = "windows")]
    _drop_registration: Option<crate::platform::station_drop::Registration>,
    selected_index: usize,
    first_visible: usize,
    visible_rows: usize,
    /// Hover tracking — when set, drives selection in single-item mode.
    hovered_index: Option<usize>,
    /// 搜索框文本。快速窗口是 `WS_EX_NOACTIVATE` 窗口，永远不会获得焦点，
    /// 键盘输入由 `platform::keyboard_hook` 转发到 `push_query_char`。
    query: String,
    /// 搜索框是否已聚焦：只有点击搜索框（或按 Tab，或开始输入）后光标才出现在框内。
    /// 快速窗口是 `WS_EX_NOACTIVATE` 窗口，这里记录的是「用户把输入目标指向了
    /// 搜索框」这一界面状态，决定光标与边框高亮。把按键从前景应用手里接过来的
    /// 是钩子的搜索态（`keyboard_hook::set_search_armed`），二者不是同一件事。
    query_focused: bool,
    /// 光标闪烁相位：`true` 表示这一帧光标可见。
    cursor_blink_on: bool,
    /// 光标闪烁循环的代号：重新聚焦时自增，旧循环据此自行退出。
    cursor_blink_generation: u64,
    /// 当前光标闪烁任务；离开搜索框聚焦时放弃它。
    _cursor_blink_task: Option<Task<()>>,
    /// 当前画面快照：最近一次 render 构建的过滤后 `(源下标, 稳定 ID)` 序列。
    /// 渲染用源下标取数据，交互用稳定 ID 解析条目身份——`state.items` 重载/重排后
    /// 源下标会指向其他条目，而 ID 始终指向同一条目。每帧渲染与搜索词/过滤
    /// 条件变化时重建，不长期缓存。
    display_indices: Vec<(usize, i64)>,

    /// Per-view image cache so thumbnails/favicons/file icons are released
    /// when the popup hides instead of living forever in the global asset cache.
    image_cache: Entity<RetainAllImageCache>,
    _appearance_subscription: Subscription,
    _font_subscription: Subscription,
    // Modifier key state (updated by WindowManager poll)
    pub(crate) shift_held: bool,
    /// Accumulated scroll delta for page-flip threshold (prevents touchpad over-scroll).
    scroll_accumulator: f32,
}

impl EventEmitter<QuickPasteEvent> for QuickPasteView {}

impl QuickPasteView {
    pub fn new(state: Entity<AppState>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance_subscription =
            cx.observe_window_appearance(window, |_this, _window, cx| cx.notify());
        let font_subscription = cx.observe_global::<gpui_component::Theme>(|_, cx| cx.notify());
        let (sender, receiver) = async_channel::unbounded();
        let drop_enabled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        #[cfg(target_os = "windows")]
        let registration = {
            use raw_window_handle::{HasWindowHandle, RawWindowHandle};
            match HasWindowHandle::window_handle(window)
                .ok()
                .map(|handle| handle.as_raw())
            {
                Some(RawWindowHandle::Win32(handle)) => crate::platform::station_drop::install(
                    handle.hwnd.get(),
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
                if weak.update(cx, |this: &mut QuickPasteView, cx| this.import_payload(payload, cx)).is_err() { break; }
            }
        });
        Self {
            state,
            dialog_open: false,
            context: None,
            active_type: None,
            importing: false,
            status: String::new(),
            _import_job: None,
            _drop_task: drop_task,
            pending_drops: std::collections::VecDeque::new(),
            drop_enabled,
            #[cfg(target_os = "windows")]
            _drop_registration: registration,
            selected_index: 0,
            first_visible: 0,
            visible_rows: VISIBLE_ROWS,
            hovered_index: None,
            query: String::new(),
            query_focused: false,
            cursor_blink_on: false,
            cursor_blink_generation: 0,
            _cursor_blink_task: None,
            display_indices: Vec::new(),

            image_cache: RetainAllImageCache::new(cx),
            _appearance_subscription: appearance_subscription,
            _font_subscription: font_subscription,
            shift_held: false,
            scroll_accumulator: 0.0,
        }
    }

    /// 基于当前画面快照归一化选中/视口位置，返回快照长度。
    /// 快照为空时清理 hover/高级模式并重绘，让画面立即进入空状态。
    fn normalize_with_display_snapshot(&mut self, cx: &mut Context<Self>) -> usize {
        let len = self.display_indices.len();
        let (selected, first) = normalize_quick_selection_for_rows(
            self.selected_index,
            self.first_visible,
            len,
            self.visible_rows,
        );
        self.selected_index = selected;
        self.first_visible = first;
        if len == 0 {
            self.hovered_index = None;
            cx.notify();
        }
        len
    }

    /// 重建画面快照并归一化选中位置，触发重绘。
    /// 用于目标条目失效后的兜底刷新（本次不执行粘贴）。
    fn refresh_display_snapshot(&mut self, cx: &mut Context<Self>) {
        self.display_indices = self.quick_display_snapshot(cx);
        self.normalize_with_display_snapshot(cx);
        cx.notify();
    }

    /// 当前搜索词命中的 `(源下标, 稳定 ID)` 快照。
    ///
    /// 搜索结果由 AppState 的共用数据库查询提供；这里过滤不可用条目。
    fn quick_display_snapshot(&self, cx: &Context<Self>) -> Vec<(usize, i64)> {
        let state = self.state.read(cx);
        // 渲染与快照取自同一个列表（`quick_items()`：共用筛选时是主列表，独立时是
        // 快速窗口自身的一页），源下标因此始终指向本条快照对应的条目。
        let items = state.quick_items();
        collect_quick_item_indices(items, |path| {
            !matches!(crate::services::file_status::cached_path_status(&path.to_string_lossy()),
                Some(crate::core::types::PathStatus::DefinitelyMissing))
        })
            .into_iter()
            .filter(|&source_index| {
                self.active_type
                    .as_deref()
                    .is_none_or(|key| crate::core::filters::matches_type(&items[source_index], key))
            })
            .map(|source_index| (source_index, items[source_index].id))
            .collect()
    }

    /// 当前搜索框文本。
    pub fn query(&self) -> &str {
        &self.query
    }

    /// 进入搜索态：点击搜索框、按 Tab，或设置里的「打开窗口时自动聚焦搜索框」。
    ///
    /// 搜索态**不借键盘焦点**。按键由键盘钩子独占并转发进搜索框，所以前台应用
    /// 既不会被打断输入，Listary、Quicker 这类启动器面板也不会把「焦点被拿走」
    /// 当成用户离开而自行关闭——那正是快速窗口存在的意义，也是这里不再借焦点的
    /// 原因。
    ///
    /// 中文搜索使用全拼与首字母，例如 `gzjh` 匹配「工作计划」。
    /// 快速窗口不接管系统输入法，任何搜索操作都不获取原生焦点。
    pub fn activate_search(&mut self, cx: &mut Context<Self>) {
        crate::platform::keyboard_hook::set_search_armed(true);
        self.focus_query(cx);
    }

    /// 在搜索态与列表态之间切换（Tab）。
    ///
    /// 进入搜索态不能只有鼠标点击一条路：Listary、Quicker 这类启动器面板会把自己
    /// 之外的点击当成「点到外面」而自行关闭——用户还没开始搜索，粘贴目标就先没了。
    /// 键盘这条入口不产生任何点击，且与点击共用同一个切换动作，两种入口不会
    /// 走出两种状态。
    pub fn toggle_search(&mut self, cx: &mut Context<Self>) {
        if self.query_focused {
            self.blur_query(cx);
        } else {
            self.activate_search(cx);
        }
    }

    /// 进入聚焦态：光标出现并开始闪烁。
    ///
    /// 已经聚焦时只把相位拉回「可见」并按真实文本光标的行为重置节奏，
    /// 不重建任务，避免连续输入时每敲一个字就重启一次闪烁循环。
    fn focus_query(&mut self, cx: &mut Context<Self>) {
        crate::platform::keyboard_hook::set_enabled(true);
        if !self.query_focused {
            self.query_focused = true;
            self.start_cursor_blink(cx);
            cx.notify();
            return;
        }
        if !self.cursor_blink_on {
            self.start_cursor_blink(cx);
            cx.notify();
        }
    }

    /// 离开搜索态并停止绘制光标；不改变任何原生窗口焦点。
    pub fn blur_query(&mut self, cx: &mut Context<Self>) {
        crate::platform::keyboard_hook::set_search_armed(false);
        if !self.query_focused {
            return;
        }
        self.query_focused = false;
        self.cursor_blink_on = false;
        // 代号失配让仍在跑的循环自行结束；同时放弃任务句柄。
        self.cursor_blink_generation = self.cursor_blink_generation.wrapping_add(1);
        self._cursor_blink_task = None;
        cx.notify();
    }

    /// 启动（或重启）光标闪烁循环。
    ///
    /// 每一轮只翻转一次相位；失去聚焦或再次聚焦时代号失配，旧循环据此退出，
    /// 因此不会有两个循环同时改同一份相位。
    fn start_cursor_blink(&mut self, cx: &mut Context<Self>) {
        self.cursor_blink_generation = self.cursor_blink_generation.wrapping_add(1);
        let generation = self.cursor_blink_generation;
        self.cursor_blink_on = true;
        self._cursor_blink_task = Some(cx.spawn(async move |weak_view, cx| loop {
            Timer::after(CURSOR_BLINK_INTERVAL).await;
            let keep_going = weak_view
                .update(cx, |view, cx| {
                    if !view.query_focused || view.cursor_blink_generation != generation {
                        return false;
                    }
                    view.cursor_blink_on = !view.cursor_blink_on;
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            if !keep_going {
                break;
            }
        }));
    }

    /// 替换搜索框文本：回到列表顶部并重绘，同时同步键盘钩子所需的
    /// 「搜索框为空」状态（数字键在空搜索框下是槽位快捷键，否则是搜索输入）。
    fn set_query(&mut self, query: String, cx: &mut Context<Self>) {
        if self.query == query {
            return;
        }
        self.query = query;
        self.state
            .update(cx, |state, _cx| state.set_quick_keyword(&self.query));
        crate::platform::keyboard_hook::set_query_empty(self.query.is_empty());
        // 回到列表顶部并按新搜索词立即重建快照：一次轮询可能整批处理
        // 「连续输入字符 + 回车」，随后的粘贴必须已经看到过滤后的列表。
        self.reset_scroll(cx);
    }

    /// 追加一个字符（键盘钩子转发的可见字符）。
    ///
    /// 输入即说明用户把输入目标放在了搜索框上：光标随之出现并闪烁。这里既不借
    /// 键盘焦点，也不代用户进入搜索态——数字键的归属由点击、Tab 或设置里的自动
    /// 聚焦决定；系统输入法始终留在主窗口，快速窗口不接管候选框（0.5.2 起），
    /// 用户没表示之前什么都不动。
    pub fn push_query_char(&mut self, character: char, cx: &mut Context<Self>) {
        let mut query = self.query.clone();
        query.push(character);
        self.set_query(query, cx);
        self.focus_query(cx);
    }

    /// 删除最后一个字符（键盘钩子的退格键）。
    pub fn pop_query_char(&mut self, cx: &mut Context<Self>) {
        if self.query.is_empty() {
            return;
        }
        let mut query = self.query.clone();
        query.pop();
        self.set_query(query, cx);
    }

    /// 清空搜索框（Esc 第一步 / 每次窗口打开）。
    pub fn clear_query(&mut self, cx: &mut Context<Self>) {
        self.set_query(String::new(), cx);
    }

    /// 每次呼出快速窗口时复位：清空搜索框、收起光标、回到列表顶部。
    pub fn reset_for_show(&mut self, cx: &mut Context<Self>) {
        self.drop_enabled.store(true, std::sync::atomic::Ordering::Relaxed);
        self.query.clear();
        self.context = None;
        self.status.clear();
        crate::platform::keyboard_hook::set_query_empty(true);
        self.blur_query(cx);
        self.reset_scroll(cx);
    }

    /// 复验目标条目 ID 在当前状态下仍可用（判定规则与画面快照一致）。
    fn verify_paste_ready(&self, item_id: i64, cx: &Context<Self>) -> bool {
        quick_item_available_by_id(
            self.state.read(cx).quick_items(),
            item_id,
            std::path::Path::exists,
        )
    }

    pub fn select_next(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        self.selected_index = (self.selected_index + 1).min(len - 1);
        self.ensure_selected_visible();
        cx.notify();
    }

    pub fn select_previous(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        self.selected_index = self.selected_index.saturating_sub(1);
        self.ensure_selected_visible();
        cx.notify();
    }

    pub fn select_next_page(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        let current_page = self.selected_index / self.visible_rows;
        let offset = self.selected_index % self.visible_rows;
        let last_page = (len - 1) / self.visible_rows;
        if current_page >= last_page {
            return;
        }
        let next_page = current_page + 1;
        self.first_visible = next_page * self.visible_rows;
        self.selected_index = (self.first_visible + offset).min(len - 1);
        cx.notify();
    }

    pub fn select_previous_page(&mut self, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        let current_page = self.selected_index / self.visible_rows;
        if current_page == 0 {
            return;
        }
        let offset = self.selected_index % self.visible_rows;
        let previous_page = current_page - 1;
        self.first_visible = previous_page * self.visible_rows;
        self.selected_index = (self.first_visible + offset).min(len - 1);
        cx.notify();
    }

    pub fn select_visible_slot(&mut self, slot: usize, cx: &mut Context<Self>) -> Option<i64> {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return None;
        }
        if slot >= self.visible_rows {
            return None;
        }
        let index = self.first_visible + slot;
        if index >= len {
            return None;
        }
        self.selected_index = index;
        self.ensure_selected_visible();
        cx.notify();
        self.selected_item_id(cx)
    }

    /// Select a specific filtered logical index (for mouse click).
    pub fn select_index(&mut self, index: usize, cx: &mut Context<Self>) {
        let len = self.normalize_with_display_snapshot(cx);
        if len == 0 {
            return;
        }
        if index >= len {
            return;
        }
        self.selected_index = index;
        self.ensure_selected_visible();
        cx.notify();
    }

    /// 基于当前画面快照解析选中条目 ID 并复验可用性。
    /// 快照元素为 `(源下标, 稳定 ID)`，交互一律用 ID 解析条目身份，
    /// `state.items` 重载/重排后仍指向同一条目；目标条目已失效时重建快照
    /// 并重绘，返回 `None`，调用方不粘贴失效项。
    pub fn selected_item_id(&mut self, cx: &mut Context<Self>) -> Option<i64> {
        let id = snapshot_selected_id(&self.display_indices, self.selected_index)?;
        if self.verify_paste_ready(id, cx) {
            Some(id)
        } else {
            self.refresh_display_snapshot(cx);
            None
        }
    }

    fn ensure_selected_visible(&mut self) {
        if self.selected_index < self.first_visible {
            self.first_visible = self.selected_index;
        }
        if self.selected_index >= self.first_visible + self.visible_rows {
            self.first_visible = self.selected_index + 1 - self.visible_rows;
        }
    }

    /// Reset scroll to top (called on filter change / window open).
    pub fn reset_scroll(&mut self, cx: &mut Context<Self>) {
        self.hovered_index = None;
        self.selected_index = 0;
        self.first_visible = 0;

        // 立即按当前搜索词和最新列表重建快照。上一会话的快照源下标已失效
        // （窗口打开时 `state.items` 会先重载），而推迟到下一帧重建会让
        // 「刚打开就回车」「刚改完过滤条件就回车」读到空快照而丢失按键。
        self.display_indices = self.quick_display_snapshot(cx);
        cx.notify();
    }

    /// Replace the image cache so decoded thumbnails/favicons/file icons are
    /// released. Called when the popup hides or the app goes to background.
    pub(crate) fn release_images_for_hide(&mut self, cx: &mut Context<Self>) {
        self.drop_enabled.store(false, std::sync::atomic::Ordering::Relaxed);
        self.image_cache = RetainAllImageCache::new(cx);
        cx.notify();
    }

    /// Redraw after a background asset (thumbnail, favicon) finished
    /// generating. The main list is refreshed via `ClipboardChanged` /
    /// `FaviconReady`; the popup needs an explicit notify.
    pub(crate) fn notify_asset_ready(&mut self, cx: &mut Context<Self>) {
        cx.notify();
    }

    fn row_data(&self, cx: &Context<Self>, available_indices: &[(usize, i64)]) -> Vec<RowData> {
        let state = self.state.read(cx);
        let auto_fetch_title = state.settings.auto_fetch_url_title;
        let items = state.quick_items();

        // 先过滤再分页：`slot` 始终是当前视口内的 0..4，数字徽标显示 slot + 1。
        available_indices
            .iter()
            .skip(self.first_visible)
            .take(self.visible_rows)
            .enumerate()
            .filter_map(|(slot, &(source_index, _))| {
                items.get(source_index).map(|item| (slot, item))
            })
            .map(|(slot, item)| {
                let remote_host = RichData::from_json(&item.rich_data).remote_host;
                let is_image =
                    item.content_type == ContentType::Image && !item.image_path.is_empty();
                // Use the shared 310px thumbnail when available; otherwise the
                // async thumbnail job is started and a placeholder is shown.
                // Never fall back to the full-size original.
                let preview_img_path = if is_image && remote_host.is_none() {
                    image_preview_path(item).map(|p| p.to_string_lossy().to_string())
                } else {
                    None
                };
                let color_swatch = if item.display_kind() == DisplayKind::Color {
                    detect_color(&item.full_text)
                        .map(|c| rgb(((c.r as u32) << 16) | ((c.g as u32) << 8) | c.b as u32))
                } else {
                    None
                };
                // Favicon cache path for link-type items
                let favicon_path = if item.meta_type == "link" {
                    let domain = url_domain(&item.full_text);
                    if !domain.is_empty() {
                        favicon_cache_path(&domain)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let (preview_label, preview_subtitle) = preview_parts(
                    item,
                    auto_fetch_title,
                    &state.settings.privacy_protection_types,
                );
                // File icon cache path for file-type items
                let file_icon_path = if item.content_type == ContentType::File
                    && remote_host.is_none()
                {
                    let data = FileData::from_json(&item.file_data);
                    data.files
                        .first()
                        .and_then(|fi| {
                            crate::ui::clipboard_card::cached_file_icon_path(&fi.path, fi.is_dir)
                        })
                        .map(|p| p.to_string_lossy().to_string())
                } else {
                    None
                };
                // Path color: invalid → danger, foreign → warn
                let path_color = if item.meta_type == "path" {
                    let foreign = !path_is_native(&item.full_text);
                    let invalid = !foreign && !crate::core::types::path_exists(&item.full_text);
                    if invalid {
                        Some(rgb(0xef4444)) // danger
                    } else if foreign {
                        Some(rgb(0xeab308)) // path_warn
                    } else {
                        None
                    }
                } else {
                    None
                };
                let styled_first_line = styled_preview(item);
                (
                    slot,
                    item.id,
                    item.is_favorite,
                    type_icon(item),
                    color_swatch,
                    preview_label,
                    preview_subtitle,
                    item.note.clone(),
                    format_relative_time(&item.updated_at),
                    preview_img_path,
                    favicon_path,
                    file_icon_path,
                    path_color,
                    styled_first_line,
                )
            })
            .collect()
    }

    pub fn set_modifiers(&mut self, shift: bool, cx: &mut Context<Self>) {
        if self.shift_held != shift {
            self.shift_held = shift;
            cx.notify();
        }
    }

    pub(crate) fn refresh_after_item_action(&mut self, item_id: i64, cx: &mut Context<Self>) {
        self.display_indices = self.quick_display_snapshot(cx);
        self.selected_index =
            selected_index_after_refresh(&self.display_indices, item_id, self.selected_index);
        self.normalize_with_display_snapshot(cx);
        self.ensure_selected_visible();
        self.hovered_index = None;
        cx.notify();
    }

    fn theme(&self, appearance: WindowAppearance, cx: &Context<Self>) -> ClippiTheme {
        ClippiTheme::from_settings(&self.state.read(cx).settings, Some(appearance))
    }
}

#[derive(Clone)]
enum FavoriteContext {
    Blank,
    Item(i64),
}

impl QuickPasteView {
    pub fn takes_keyboard(&self, cx: &App) -> bool {
        !self.dialog_open && (!self.state.read(cx).settings.favorites_pinned || self.query_focused)
    }
    pub fn context_open(&self) -> bool {
        self.context.is_some()
    }
    pub fn close_context(&mut self, cx: &mut Context<Self>) {
        self.context = None;
        crate::platform::keyboard_hook::set_enabled(self.takes_keyboard(cx));
        cx.notify();
    }
    pub fn keep_open(&self, cx: &App) -> bool {
        self.dialog_open
            || self.context.is_some()
            || self.state.read(cx).settings.favorites_pinned
            || self.importing
    }
    pub(crate) fn import_payload(&mut self, payload: crate::platform::station_drop::Payload, cx: &mut Context<Self>) {
        self.pending_drops.push_back(payload);
        self.process_drop_queue(cx);
    }
    fn process_drop_queue(&mut self, cx: &mut Context<Self>) {
        if self.importing { return; }
        if let Some(payload) = self.pending_drops.pop_front() {
            let images = crate::core::paths::images_dir();
            self.start_import(move || crate::services::favorites::prepare(payload, &images), cx);
        }
    }
    pub fn start_import(
        &mut self,
        operation: impl FnOnce() -> Result<Vec<ClipboardItem>, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.importing {
            return;
        }
        self.importing = true;
        self.status = "正在收藏…".into();
        self._import_job = Some(cx.spawn(async move |weak, cx| {
            let result = cx.background_spawn(async move { operation() }).await;
            let _ = weak.update(cx, |this, cx| {
                this.importing = false;
                let view = cx.entity();
                cx.defer(move |cx| view.update(cx, |view, cx| view.process_drop_queue(cx)));
                let result = result.and_then(|items| {
                    this.state.update(cx, |state, cx| {
                        let result = state.import_favorites(items);
                        cx.notify();
                        result
                    })
                });
                this.status = match result {
                    Ok(count) => format!("已收藏 {count} 项"),
                    Err(error) => error,
                };
                this.reset_scroll(cx);
            });
        }));
        cx.notify();
    }
    #[cfg(target_os = "windows")]
    pub(crate) fn capture_browser_url(&mut self, cx: &mut Context<Self>) {
        if self.importing {
            return;
        }
        self.status.clear();
        let action_id = self.state.read(cx).settings.favorites_quicker_action_id.clone();
        cx.spawn(async move |weak, cx| {
            let result = cx
                .background_spawn(async move { crate::platform::launch::request_browser_url(&action_id) })
                .await;
            if let Err(error) = result {
                let _ = weak.update(cx, |this, cx| {
                    this.status = error;
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    fn render_context(&self, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let (context, position) = self.context.as_ref()?;
        let state = self.state.read(cx);
        let theme = self.theme(window.appearance(), cx);
        let mut actions: Vec<(String, String)> = Vec::new();
        match context {
            FavoriteContext::Blank => {
                actions.extend(
                    [
                        ("添加自定义条目", "new-item"),
                        #[cfg(target_os = "windows")]
                        ("收藏当前网址", "capture-url"),
                        ("收藏当前文件夹", "capture-folder"),
                        ("收藏当前剪贴板内容", "capture-clipboard"),
                    ]
                    .map(|(label, command)| (label.into(), command.into())),
                );
            }
            FavoriteContext::Item(id) => {
                if let Ok(Some(item)) = state.db.get_by_id(*id) {
                    let (modes, _) =
                        compute_advanced_actions(&item, &state.settings.image_alt_mode);
                    for mode in modes {
                        let label = match mode.as_str() {
                            "bitmap" => "粘贴为位图",
                            "path" => "粘贴图片路径",
                            "ocr" => "粘贴 OCR 文本",
                            "rgb" => "粘贴为 RGB",
                            "hex" => "粘贴为 HEX",
                            "file_path" => "粘贴文件路径",
                            "favorite" => "取消收藏",
                            _ => "粘贴",
                        };
                        actions.push((label.into(), format!("action:{id}:{mode}")));
                    }
                    actions.push(("以纯文本粘贴".into(), format!("plain:{id}")));
                    actions.push(("加入中转站".into(), format!("station:{id}")));
                    if item.content_type == ContentType::File
                        || matches!(item.meta_type.as_str(), "link" | "path")
                    {
                        actions.push(("默认程序打开".into(), format!("open:{id}")));
                    }
                }
                if state.db.get_by_id(*id).ok().flatten().is_some_and(|item| {
                    !matches!(item.content_type, ContentType::Image | ContentType::File)
                }) {
                    actions.push(("编辑".into(), format!("edit:{id}")));
                }
                actions.push(("设置备注".into(), format!("note:{id}")));
            }
        }
        let max_height = f32::from(window.viewport_size().height) - 10.;
        let x = f32::from(position.x).min((f32::from(window.viewport_size().width) - 220.).max(0.));
        let y = f32::from(position.y).min((max_height - actions.len() as f32 * 30.).max(0.));
        let view = cx.entity();
        let outside_view = view.clone();
        Some(
            div()
                .id("favorites-context")
                .on_mouse_down_out(move |event, _, cx| {
                    if event.button == MouseButton::Left {
                        outside_view.update(cx, |view, cx| view.close_context(cx));
                        cx.stop_propagation();
                    }
                })
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(220.))
                .max_h(px(max_height.max(30.)))
                .overflow_y_scroll()
                .p(px(5.))
                .rounded(px(7.))
                .border_1()
                .border_color(theme.divider)
                .bg(theme.surface)
                .shadow_md()
                .children(
                    actions
                        .into_iter()
                        .enumerate()
                        .map(|(index, (label, command))| {
                            let view = view.clone();
                            div()
                                .id(("favorite-menu-action", index))
                                .px(px(8.))
                                .py(px(6.))
                                .rounded(px(4.))
                                .text_size(fs(12.))
                                .text_color(theme.text_1)
                                .cursor_pointer()
                                .hover(|style| style.bg(theme.accent_soft))
                                .child(label)
                                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                    view.update(cx, |view, cx| {
                                        view.menu_action(&command, window, cx)
                                    });
                                    cx.stop_propagation();
                                })
                        }),
                )
                .into_any_element(),
        )
    }
    fn menu_action(&mut self, command: &str, _: &mut Window, cx: &mut Context<Self>) {
        self.close_context(cx);
        let (action, argument) = command.split_once(':').unwrap_or((command, ""));
        match action {
            "new-item" => cx.emit(QuickPasteEvent::Editor(super::favorites_dialog::Mode::New)),
            "action" => {
                if let Some((id, mode)) = argument.split_once(':') {
                    if let Ok(id) = id.parse::<i64>() {
                        let valid = self
                            .state
                            .read(cx)
                            .db
                            .get_by_id(id)
                            .ok()
                            .flatten()
                            .is_some_and(|item| {
                                compute_advanced_actions(
                                    &item,
                                    &self.state.read(cx).settings.image_alt_mode,
                                )
                                .0
                                .iter()
                                .any(|candidate| candidate == mode)
                            });
                        if valid {
                            if let Some(mode) = remembered_image_paste_mode(mode) {
                                self.state.update(cx, |state, _| {
                                    state.settings.image_alt_mode = mode.into();
                                    state.settings.save();
                                });
                            }
                            cx.emit(QuickPasteEvent::PasteAlt(id, mode.into()));
                        }
                    }
                }
            }
            "plain" => {
                if let Ok(id) = argument.parse() {
                    cx.emit(QuickPasteEvent::PastePlain(id));
                }
            }
            "open" => {
                if let Ok(id) = argument.parse() {
                    cx.emit(QuickPasteEvent::Open(id));
                }
            }
            "station" => {
                if let Ok(id) = argument.parse::<i64>() {
                    cx.emit(QuickPasteEvent::AddToStation(id));
                }
            }
            "edit" | "note" => {
                if let Ok(id) = argument.parse() {
                    let mode = if action == "edit" {
                        super::favorites_dialog::Mode::Edit(id)
                    } else {
                        super::favorites_dialog::Mode::Note(id)
                    };
                    cx.emit(QuickPasteEvent::Editor(mode));
                }
            }
            "capture-clipboard" => self.start_import(
                || crate::platform::clipboard::capture_favorite().map(|item| vec![item]),
                cx,
            ),
            "capture-folder" => {
                #[cfg(target_os = "windows")]
                let target = unsafe {
                    windows_sys::Win32::UI::WindowsAndMessaging::GetForegroundWindow() as isize
                };
                #[cfg(not(target_os = "windows"))]
                let target = 0;
                let images = crate::core::paths::images_dir();
                self.start_import(
                    move || crate::services::favorites::current_folder(target, &images),
                    cx,
                );
            }
            #[cfg(target_os = "windows")]
            "capture-url" => cx.emit(QuickPasteEvent::CaptureUrl),
            _ => {}
        }
        cx.notify();
    }
}

impl Render for QuickPasteView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::ui::font::sync_window_rem_size(window);
        let theme = self.theme(window.appearance(), cx);
        let viewport = window.viewport_size();
        let window_h = f32::from(viewport.height).max(1.0);
        let bars = quick_bars_height();
        self.visible_rows = ((window_h - bars - HINT_BAR_HEIGHT - LIST_INSET * 2.0) / ROW_HEIGHT)
            .floor()
            .max(1.0) as usize;
        let view_entity = cx.entity();

        // 搜索框内容与空状态文案。提示文本、输入内容与光标分属不同层级：
        // 未聚焦且没有输入时只显示提示文本，聚焦后提示文本让位给输入内容与光标。
        let query_text: SharedString = self.query.clone().into();
        let empty_text: SharedString = if self.query.is_empty() {
            "暂无收藏内容".into()
        } else {
            "没有匹配的条目".into()
        };

        // 搜索框文本层：空且未聚焦时是「搜索」提示文本，否则是用户输入。
        let query_text_layer: Option<AnyElement> = if self.query.is_empty() {
            (!self.query_focused).then(|| {
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(fs(11.0))
                    .text_color(theme.text_3)
                    .child("搜索")
                    .into_any_element()
            })
        } else {
            Some(
                div()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(fs(11.0))
                    .text_color(theme.text_1)
                    .child(query_text)
                    .into_any_element(),
            )
        };
        // 光标层：点击搜索框（或开始输入）后才出现，并按半周期闪烁。
        let caret_layer: Option<AnyElement> =
            (self.query_focused && self.cursor_blink_on).then(|| {
                div()
                    .w(px(1.0))
                    .h(px(11.0))
                    .flex_shrink_0()
                    .bg(theme.accent)
                    .into_any_element()
            });
        // ── 搜索词过滤后有效 `(源下标, 稳定 ID)` 快照 ──
        // 当次渲染的显示数量、空状态、行数据、选中态与高级粘贴浮层统一复用，
        // 同时存入 `display_indices` 供交互入口解析条目身份，避免同一帧内重复扫描。
        self.display_indices = self.quick_display_snapshot(cx);
        // 剪贴板刷新、排序变化或源文件失效后，把选中/视口位置收缩回有效序列内。
        let (selected, first) = normalize_quick_selection_for_rows(
            self.selected_index,
            self.first_visible,
            self.display_indices.len(),
            self.visible_rows,
        );
        self.selected_index = selected;
        self.first_visible = first;
        if self
            .hovered_index
            .is_some_and(|h| h >= self.display_indices.len())
        {
            self.hovered_index = None;
        }
        let items_count = self.display_indices.len();
        let show_original_on_hover = self.state.read(cx).settings.show_original_on_hover;
        let filters = super::filter_bar::visible_filter_types(
            &self.state.read(cx).settings.type_filter_config,
        );
        let pinned = self.state.read(cx).settings.favorites_pinned;
        let context_menu = self.render_context(window, cx);
        div()
            .font_family(gpui_component::Theme::global(cx).font_family.clone())
            .text_size(fs(13.))
            .relative()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.import_payload(
                    crate::platform::station_drop::Payload::Paths(paths.paths().to_vec()),
                    cx,
                );
                cx.stop_propagation();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, _, cx| {
                    this.context = Some((FavoriteContext::Blank, event.position));
                    crate::platform::keyboard_hook::set_enabled(true);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .size_full()
            // Paint the entire rectangular window. Windows clips it with the
            // DWM frame and macOS with the rounded `NSWindow` content layer, so
            // both are antialiased by the system. Only Linux has no frame to lean
            // on, so it keeps the app-drawn corner instead of exposing
            // transparent wedges.
            .when(
                cfg!(not(any(target_os = "windows", target_os = "macos"))),
                |popup| {
                    popup
                        .rounded(px(QUICK_WINDOW_CORNER_RADIUS))
                        .overflow_hidden()
                },
            )
            .bg(theme.bg)
            .flex()
            .flex_col()
            .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _window, cx| {
                let pixel = ev.delta.pixel_delta(px(16.0));
                // Extract f32 from Pixels via Div (Pixels / Pixels = f32).
                let dy = pixel.y / px(1.0);
                // Reset accumulator on direction change to avoid momentum carry-over.
                if dy.signum() != this.scroll_accumulator.signum() && this.scroll_accumulator != 0.0
                {
                    this.scroll_accumulator = 0.0;
                }
                this.scroll_accumulator += dy;
                // Page-flip threshold: ROW_HEIGHT pixels triggers one page scroll.
                let threshold = ROW_HEIGHT;
                while this.scroll_accumulator <= -threshold {
                    this.scroll_accumulator += threshold;
                    this.select_next_page(cx);
                }
                while this.scroll_accumulator >= threshold {
                    this.scroll_accumulator -= threshold;
                    this.select_previous_page(cx);
                }
            }))
            .child(
                div()
                    .h(px(FAVORITES_TITLE_HEIGHT))
                    .px(px(HORIZONTAL_PADDING))
                    .flex()
                    .items_center()
                    .text_size(fs(12.))
                    .font_weight(FontWeight::BOLD)
                    .text_color(theme.text_1)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .truncate()
                            .child(if self.status.is_empty() {
                                "收藏面板".to_string()
                            } else {
                                self.status.clone()
                            })
                            .window_control_area(WindowControlArea::Drag),
                    )
                    .child(
                        div()
                            .id("favorites-pin")
                            .text_size(fs(10.))
                            .px(px(7.))
                            .cursor_pointer()
                            .text_color(if pinned { theme.accent } else { theme.text_2 })
                            .child(if pinned { "取消置顶" } else { "置顶" })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |state, cx| {
                                        state.settings.favorites_pinned =
                                            !state.settings.favorites_pinned;
                                        state.settings.save();
                                        cx.notify();
                                    });
                                    if this.state.read(cx).settings.favorites_pinned {
                                        this.blur_query(cx);
                                        crate::platform::keyboard_hook::set_enabled(false);
                                    } else {
                                        crate::platform::keyboard_hook::set_enabled(true);
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                }),
                            ),
                    )
                    .children(
                        [
                            (FavoritesSort::Manual, "手动"),
                            (FavoritesSort::Time, "时间↓"),
                            (FavoritesSort::Name, "名称↑"),
                        ]
                        .into_iter()
                        .map(|(mode, label)| {
                            let view = view_entity.clone();
                            let active = self.state.read(cx).settings.favorites_sort == mode;
                            div()
                                .id(("favorites-sort", mode as usize))
                                .px(px(6.))
                                .py(px(2.))
                                .rounded(px(4.))
                                .text_size(fs(10.))
                                .cursor_pointer()
                                .text_color(if active { theme.accent } else { theme.text_2 })
                                .when(active, |button| button.bg(theme.accent_soft))
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    cx.stop_propagation();
                                    view.update(cx, |view, cx| {
                                        view.state.update(cx, |state, cx| {
                                            state.set_favorites_sort(mode);
                                            cx.notify();
                                        });
                                        view.reset_scroll(cx);
                                    });
                                })
                                .child(label)
                        }),
                    ),
            )
            .child(
                div()
                    .id("favorites-type-scroll")
                    .overflow_x_scroll()
                    .h(px(TYPE_BAR_HEIGHT))
                    .px(px(HORIZONTAL_PADDING))
                    .flex()
                    .items_center()
                    .gap(px(5.))
                    .child(
                        div()
                            .id("favorites-type-all")
                            .px(px(7.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .text_size(fs(11.))
                            .text_color(if self.active_type.is_none() {
                                theme.accent
                            } else {
                                theme.text_2
                            })
                            .font_weight(if self.active_type.is_none() {
                                FontWeight::BOLD
                            } else {
                                FontWeight::default()
                            })
                            .cursor_pointer()
                            .when(self.active_type.is_none(), |button| {
                                button.bg(theme.accent_soft)
                            })
                            .child("全部")
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.active_type = None;
                                    this.reset_scroll(cx);
                                    cx.stop_propagation();
                                }),
                            ),
                    )
                    .children(filters.into_iter().map(|filter| {
                        let key = filter.key;
                        let selected = self.active_type.as_deref() == Some(key);
                        let color = if selected { theme.accent } else { theme.text_2 };
                        div()
                            .id(SharedString::from(format!("favorites-type-{key}")))
                            .px(px(7.))
                            .py(px(3.))
                            .rounded(px(4.))
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .gap(px(2.))
                            .cursor_pointer()
                            .when(selected, |button| button.bg(theme.accent_soft))
                            .child(
                                div()
                                    .font_family("iconfont")
                                    .text_size(fs(12.))
                                    .text_color(color)
                                    .child(filter.icon),
                            )
                            .child(
                                div()
                                    .text_size(fs(11.))
                                    .text_color(color)
                                    .font_weight(if selected {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::default()
                                    })
                                    .child(filter.label_key.text()),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    this.active_type = if this.active_type.as_deref() == Some(key) {
                                        None
                                    } else {
                                        Some(key.to_string())
                                    };
                                    this.reset_scroll(cx);
                                    cx.stop_propagation();
                                }),
                            )
                    })),
            )
            // ── List viewport ──
            // Outer container has overflow_hidden + rounded(10px) so all
            // corners are clipped uniformly — no separate inset radius needed.
            .child(
                div()
                    .flex_1()
                    .min_h(px(0.0))
                    .mx(px(LIST_INSET))
                    .pt(px(LIST_INSET))
                    .flex()
                    .flex_col()
                    .pb(px(LIST_INSET))
                    .on_mouse_move({
                        let ve_clear = view_entity.clone();
                        move |_ev, _window, cx| {
                            ve_clear.update(cx, |view, cx| {
                                if view.hovered_index.is_some() {
                                    view.hovered_index = None;
                                    cx.notify();
                                }
                            });
                        }
                    })
                    .when(items_count == 0, |list| {
                        list.child(
                            div()
                                .flex_1()
                                .min_h(px(0.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(fs(13.0))
                                .text_color(theme.text_2)
                                .child(empty_text),
                        )
                    })
                    .children({
                        let t = theme.clone();
                        let selected_index = self.selected_index;
                        let first_visible = self.first_visible;
                        let image_cache = self.image_cache.clone();
                        let view_entity = cx.entity();
                        // 搜索词与高亮配色：分词用主列表那套 `split_keyword_terms`，
                        // 配色用同一组主题令牌（`accent_highlight` /
                        // `accent_highlight_text`，主列表卡片也取这两个）。
                        let terms = crate::core::search::split_keyword_terms(&self.query);
                        let highlight_bg = theme.accent_highlight();
                        let highlight_text = theme.accent_highlight_text();
                        self.row_data(cx, &self.display_indices)
                            .into_iter()
                            .map(
                                move |(
                                    slot,
                                    item_id,
                                    is_favorite,
                                    icon,
                                    color_swatch,
                                    preview,
                                    preview_subtitle,
                                    note,
                                    time,
                                    img_path,
                                    favicon_path,
                                    file_icon_path,
                                    path_color,
                                    styled_first_line,
                                )| {
                                    // 过滤后逻辑下标：选中态、hover 与鼠标交互共用同一坐标系。
                                    let index = first_visible + slot;
                                    let selected = index == selected_index;
                                    let t = t.clone();
                                    let ve = view_entity.clone();
                                    let drag_label: String = preview.chars().take(48).collect();

                                    let row_terms = terms.clone();
                                    let note_matches = !row_terms.is_empty()
                                        && crate::core::search::contains_match(&note, &row_terms);
                                    let content_matches = !row_terms.is_empty()
                                        && (crate::core::search::contains_match(
                                            &preview, &row_terms,
                                        ) || preview_subtitle.as_deref().is_some_and(
                                            |subtitle| {
                                                crate::core::search::contains_match(
                                                    subtitle, &row_terms,
                                                )
                                            },
                                        ));
                                    let show_note = !(note.is_empty()
                                        || show_original_on_hover && selected
                                        || content_matches && !note_matches);
                                    let content_cell = if show_note {
                                        quick_line_cell(
                                            note,
                                            &row_terms,
                                            t.text_2,
                                            highlight_bg,
                                            highlight_text,
                                            12.0,
                                            QUICK_HIGHLIGHT_LEADING_CHARS,
                                        )
                                        .into_any_element()
                                    } else if let Some(ref path) = img_path {
                                        let thumb_h = ROW_HEIGHT - 6.0;
                                        div()
                                            .flex_1()
                                            .h(px(thumb_h))
                                            .rounded(px(4.0))
                                            .overflow_hidden()
                                            .flex()
                                            .items_center()
                                            .child(
                                                gpui::img(std::path::Path::new(path))
                                                    .image_cache(&image_cache)
                                                    .h(px(thumb_h))
                                                    .object_fit(ObjectFit::Contain),
                                            )
                                            .into_any_element()
                                    } else if let Some(subtitle) = preview_subtitle {
                                        // Rich label + dimmed subtitle (URL / Path / File)
                                        let label_color = path_color.unwrap_or(t.text_1);
                                        // 标签与副标题各自过一遍高亮渲染器：命中点只可能
                                        // 落在其中一个里，命中的那个会自己把命中点拉到可见
                                        // 范围内，另一个原样显示。
                                        let label = quick_line_cell(
                                            preview,
                                            &row_terms,
                                            label_color,
                                            highlight_bg,
                                            highlight_text,
                                            13.0,
                                            QUICK_HIGHLIGHT_LEADING_CHARS,
                                        )
                                        // Size the label to its text instead of sharing
                                        // unused width equally with the subtitle.
                                        .flex_initial()
                                        .min_w(px(0.0));
                                        let subtitle = quick_line_cell(
                                            subtitle,
                                            &row_terms,
                                            t.text_3,
                                            highlight_bg,
                                            highlight_text,
                                            13.0,
                                            QUICK_HIGHLIGHT_SUBTITLE_LEADING_CHARS,
                                        );
                                        div()
                                            .flex_1()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .overflow_hidden()
                                            .child(label)
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .text_size(fs(13.0))
                                                    .text_color(t.text_3)
                                                    .whitespace_nowrap()
                                                    .child(" - "),
                                            )
                                            .child(subtitle)
                                            .into_any_element()
                                    } else if let Some(spans) = styled_first_line {
                                        // Rich text with inline colours — render styled spans inline.
                                        // 命中段由主列表那套富文本高亮切分并保留原本的行内
                                        // 颜色；没有搜索词时原样返回。
                                        let spans = rich_preview::highlight_styled_html_lines(
                                            vec![spans],
                                            &row_terms,
                                            highlight_bg,
                                            highlight_text,
                                        )
                                        .into_iter()
                                        .next()
                                        .unwrap_or_default();
                                        div()
                                            .flex_1()
                                            .overflow_hidden()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .whitespace_nowrap()
                                            .children(spans.into_iter().map(|span| {
                                                let mut d = div()
                                                    .text_size(fs(13.0))
                                                    .text_color(span.color.unwrap_or(t.text_1))
                                                    .font_weight(
                                                        span.font_weight.unwrap_or_default(),
                                                    );
                                                if span.font_style == Some(FontStyle::Italic) {
                                                    d = d.italic();
                                                }
                                                if let Some(bg) = span.background_color {
                                                    d = d.text_bg(bg);
                                                }
                                                d.child(span.text)
                                            }))
                                            .into_any_element()
                                    } else {
                                        // No note, or selected with show_original_on_hover → show original (masked)
                                        quick_line_cell(
                                            preview,
                                            &row_terms,
                                            t.text_1,
                                            highlight_bg,
                                            highlight_text,
                                            13.0,
                                            QUICK_HIGHLIGHT_LEADING_CHARS,
                                        )
                                        .into_any_element()
                                    };

                                    let drag = ReorderDrag::new(ReorderKey::Favorite(item_id), {
                                        let text = drag_label.clone();
                                        let theme = t.clone();
                                        move || {
                                            div()
                                                .h(px(ROW_HEIGHT))
                                                .bg(theme.surface)
                                                .px(px(10.))
                                                .child(text.clone())
                                                .into_any_element()
                                        }
                                    });
                                    let handle = reorder::drag_source(
                                        reorder::drag_grip(&t)
                                            .id(("favorite-grip", item_id as u64))
                                            .cursor(reorder::GRAB_CURSOR)
                                            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                                                cx.stop_propagation()
                                            }),
                                        drag.clone(),
                                    );
                                    let row = div()
                                        .id(("favorite-row", item_id as u64))
                                        .on_mouse_down(MouseButton::Right, {
                                            let view = ve.clone();
                                            move |event: &MouseDownEvent, _, cx| {
                                                view.update(cx, |view, cx| {
                                                    view.context = Some((
                                                        FavoriteContext::Item(item_id),
                                                        event.position,
                                                    ));
                                                    crate::platform::keyboard_hook::set_enabled(
                                                        true,
                                                    );
                                                    cx.notify();
                                                });
                                                cx.stop_propagation();
                                            }
                                        })
                                        .relative()
                                        .h(px(ROW_HEIGHT))
                                        .flex_shrink_0()
                                        .px(px(HORIZONTAL_PADDING - LIST_INSET))
                                        .rounded(px(6.0))
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .bg(if selected {
                                            t.accent_overlay()
                                        } else {
                                            rgba(0x00000000)
                                        })
                                        .when(is_favorite, |row| {
                                            row.child(
                                                div()
                                                    .absolute()
                                                    .left(px(0.0))
                                                    .top(px(4.0))
                                                    .bottom(px(4.0))
                                                    .w(px(3.0))
                                                    .rounded(px(2.0))
                                                    .bg(t.fav_color),
                                            )
                                        })
                                        .on_mouse_move({
                                            let ve_hover = ve.clone();
                                            move |_ev, _window, cx| {
                                                cx.stop_propagation();
                                                ve_hover.update(cx, |view, cx| {
                                                    if view.hovered_index != Some(index) {
                                                        view.hovered_index = Some(index);
                                                        view.selected_index = index;
                                                        view.ensure_selected_visible();
                                                        cx.notify();
                                                    }
                                                });
                                            }
                                        })
                                        .cursor(CursorStyle::PointingHand)
                                        .on_mouse_down(MouseButton::Left, {
                                            let ve2 = ve.clone();
                                            let ve3 = ve.clone();
                                            move |ev, _window, cx| {
                                                if ve2.read(cx).context_open() {
                                                    ve2.update(cx, |view, cx| {
                                                        view.close_context(cx)
                                                    });
                                                    cx.stop_propagation();
                                                    return;
                                                }
                                                // Single-click: select + paste。
                                                // 不直接发送渲染时捕获的 item_id：由视图基于
                                                // 当前画面快照重新解析 ID 并复验，避免源文件在
                                                // 渲染后失效时仍粘贴已失效条目。
                                                if ev.click_count == 1 {
                                                    let paste_id = ve2.update(cx, |view, cx| {
                                                        view.select_index(index, cx);
                                                        view.selected_item_id(cx)
                                                    });
                                                    let Some(id) = paste_id else {
                                                        // 目标已失效：画面已刷新，不发送事件。
                                                        return;
                                                    };
                                                    if ev.modifiers.shift {
                                                        ve3.update(cx, |_, cx| {
                                                            cx.emit(QuickPasteEvent::PastePlain(
                                                                id,
                                                            ));
                                                        });
                                                    } else {
                                                        ve3.update(cx, |view, cx| {
                                                            let opens = view
                                                                .state
                                                                .read(cx)
                                                                .db
                                                                .get_by_id(id)
                                                                .ok()
                                                                .flatten()
                                                                .is_some_and(|item| {
                                                                    item.content_type
                                                                        == ContentType::File
                                                                        || matches!(
                                                                            item.meta_type.as_str(),
                                                                            "link" | "path"
                                                                        )
                                                                });
                                                            cx.emit(if opens {
                                                                QuickPasteEvent::Open(id)
                                                            } else {
                                                                QuickPasteEvent::Paste(id)
                                                            });
                                                        });
                                                    }
                                                }
                                            }
                                        })
                                        .child(handle)
                                        // Slot number badge
                                        .child(
                                            div()
                                                .w(px(22.0))
                                                .h(px(22.0))
                                                .rounded(px(5.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .bg(if selected {
                                                    t.accent
                                                } else {
                                                    rgba(0x00000000)
                                                })
                                                .text_color(if selected {
                                                    rgb(0xffffff)
                                                } else {
                                                    t.text_2
                                                })
                                                .text_size(fs(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .child((slot + 1).to_string()),
                                        )
                                        // Type icon / color swatch
                                        .child(if let Some(swatch) = color_swatch {
                                            let swatch_border = color_border_for_swatch(swatch);
                                            div()
                                                .w(px(16.0))
                                                .h(px(16.0))
                                                .rounded(px(3.0))
                                                .bg(swatch)
                                                .border(px(1.0))
                                                .border_color(swatch_border)
                                                .into_any_element()
                                        } else if let Some(ref fav_path) = favicon_path {
                                            // Favicon image for link-type items
                                            gpui::img(std::path::Path::new(fav_path))
                                                .image_cache(&image_cache)
                                                .w(px(16.0))
                                                .h(px(16.0))
                                                .rounded(px(3.0))
                                                .into_any_element()
                                        } else if let Some(ref ficon_path) = file_icon_path {
                                            // File extension icon
                                            gpui::img(std::path::Path::new(ficon_path))
                                                .image_cache(&image_cache)
                                                .w(px(16.0))
                                                .h(px(16.0))
                                                .rounded(px(3.0))
                                                .into_any_element()
                                        } else {
                                            div()
                                                .w(px(16.0))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .text_size(fs(12.0))
                                                .font_family("iconfont")
                                                .text_color(if selected {
                                                    t.accent
                                                } else {
                                                    t.text_2
                                                })
                                                .child(icon)
                                                .into_any_element()
                                        })
                                        .child(content_cell)
                                        // Relative time
                                        .child(
                                            div()
                                                .text_size(fs(10.0))
                                                .text_color(t.text_3)
                                                .whitespace_nowrap()
                                                .child(time),
                                        );
                                    let row = reorder::track_drag_bounds(row, &drag);
                                    reorder::drop_target(
                                        row,
                                        ReorderKey::Favorite(item_id),
                                        false,
                                        &t,
                                        {
                                            let view = ve.clone();
                                            move |source, after, _, cx| {
                                                let ReorderKey::Favorite(source_id) = source;
                                                view.update(cx, |view, cx| {
                                                    view.state.update(cx, |state, cx| {
                                                        state.reorder_favorite(
                                                            source_id, item_id, after,
                                                        );
                                                        cx.notify();
                                                    });
                                                    view.refresh_after_item_action(source_id, cx);
                                                });
                                            }
                                        },
                                    )
                                    .into_any_element()
                                },
                            )
                            .collect::<Vec<_>>()
                    }),
            )
            // ── Bottom hint bar: hints on the left, search field on the right ──
            .child(
                div()
                    .h(px(HINT_BAR_HEIGHT))
                    .w_full()
                    .px(px(HORIZONTAL_PADDING))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .text_size(fs(10.0))
                    .text_color(theme.text_3)
                    .border_t(px(1.0))
                    .border_color(theme.divider)
                    // The hint group yields space first so the search field keeps
                    // its full width even when a held modifier lengthens a label.
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .overflow_hidden()
                            .child(
                                div()
                                    .font_family("iconfont")
                                    .text_size(fs(12.0))
                                    .child("\u{e66b}"),
                            )
                            .child(div().whitespace_nowrap().child("Enter 粘贴"))
                            .child(
                                div()
                                    .whitespace_nowrap()
                                    .when(self.shift_held, |s| {
                                        s.text_size(fs(10.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.accent)
                                    })
                                    .child(if self.shift_held {
                                        "Shift 纯文本粘贴"
                                    } else {
                                        "Shift 纯文本"
                                    }),
                            ),
                    )
                    // Search field. The popup never takes focus, so this renders
                    // the hook-driven query instead of being an input widget.
                    // 点击后才进入聚焦态：聚焦前只显示「搜索」提示文本，聚焦后
                    // 提示文本让位给输入内容与闪烁光标。
                    .child(
                        div()
                            .w(px(QUICK_SEARCH_WIDTH))
                            .h(px(QUICK_SEARCH_HEIGHT))
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .px(px(6.0))
                            .rounded(px(5.0))
                            .bg(theme.panel_input_bg)
                            .border(px(1.0))
                            .border_color(if self.query_focused {
                                theme.accent
                            } else {
                                theme.divider
                            })
                            .cursor(CursorStyle::IBeam)
                            .on_mouse_down(MouseButton::Left, {
                                let view = view_entity.clone();
                                move |_ev, _window, cx| {
                                    view.update(cx, |view, cx| view.activate_search(cx));
                                }
                            })
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .font_family("iconfont")
                                    .text_size(fs(11.0))
                                    .text_color(theme.text_3)
                                    .child("\u{e688}"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(2.0))
                                    .overflow_hidden()
                                    .children(query_text_layer)
                                    .children(caret_layer),
                            ),
                    ),
            )
            .children(context_menu)
    }
}

// ── Helpers (adapted from clipboard_card.rs) ──

fn type_icon(item: &ClipboardItem) -> &'static str {
    if item.meta_type == "email" {
        return "\u{e604}";
    }
    if item.meta_type == "phone" {
        return "\u{e966}";
    }
    if item.content_type == ContentType::Image
        && crate::core::types::RichData::from_json(&item.rich_data)
            .qr_text
            .is_some()
    {
        return "\u{e605}";
    }
    match item.display_kind() {
        DisplayKind::PlainText => "\u{e606}",
        DisplayKind::Html | DisplayKind::Markdown | DisplayKind::Rtf => "\u{e853}",
        DisplayKind::Image => "\u{e626}",
        DisplayKind::File => "\u{e68a}",
        DisplayKind::Link => "\u{e6d7}",
        DisplayKind::Path => "\u{e60f}",
        DisplayKind::Color => "\u{e608}",
        DisplayKind::Email => "\u{e604}",
        DisplayKind::Phone => "\u{e966}",
        DisplayKind::Secret => "\u{e612}",
    }
}

/// Split preview into (label, optional_subtitle) for rich display.
/// URL: (site/domain, page title or path)  Path: (leaf, full path)
/// Extract the first line of styled HTML for quick-window preview.
/// Returns `None` when the item has no styled HTML → falls back to plain text.
fn styled_preview(item: &ClipboardItem) -> Option<Vec<rich_preview::StyledHtmlSpan>> {
    let rich = RichData::from_json(&item.rich_data);
    let html = rich.html.as_deref()?;
    if html.trim().is_empty() {
        return None;
    }
    // The full entry parses the raw `rich.html` (including `<head>` /
    // `<style>` class rules) and returns the first line.
    let lines = rich_preview::parse_styled_html_lines_full(html)?;
    lines.into_iter().next()
}

fn preview_parts(
    item: &ClipboardItem,
    auto_fetch_title: bool,
    privacy_types: &[String],
) -> (String, Option<String>) {
    let remote_host = RichData::from_json(&item.rich_data).remote_host;
    let raw = match item.content_type {
        ContentType::Image => {
            if remote_host.is_some() {
                let path = item.image_path.clone();
                let name = std::path::Path::new(&path)
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("Image")
                    .to_string();
                return (name, Some(path));
            }
            let label = if item.image_width > 0 && item.image_height > 0 {
                format!("Image {}×{}", item.image_width, item.image_height)
            } else {
                "Image".to_string()
            };
            return (label, None);
        }
        ContentType::File => {
            let data = FileData::from_json(&item.file_data);
            if data.files.is_empty() {
                return (item.full_text.clone(), None);
            }
            let first_name = data.files[0].name.clone();
            if data.files.len() == 1 {
                let subtitle = remote_host.map(|_| data.files[0].path.clone());
                return (first_name, subtitle);
            }
            // Multiple files: first name as label, "等N个文件" as faded subtitle
            let count_label = crate::core::i18n_keys::I18nKey::QuickFileCount
                .fmt(&[&data.files.len().to_string()]);
            return (first_name, Some(count_label));
        }
        _ => {
            // ── URL: site name + page title (or domain + path fallback) ──
            if item.meta_type == "link" {
                let masked_url =
                    sensitive_preview_to_text_with_types(&item.full_text, "link", privacy_types);
                let domain = url_domain(&item.full_text);
                let path = url_path(&masked_url);
                if auto_fetch_title {
                    let rd = RichData::from_json(&item.rich_data);
                    if let Some(title) = rd.page_title {
                        let site = url_site_name(&item.full_text);
                        return (site, Some(title));
                    }
                }
                // Fallback: domain (label) + path (subtitle)
                if !domain.is_empty() && !path.is_empty() && path != "/" {
                    return (domain, Some(path));
                }
                return (masked_url, None);
            }
            // ── Path: leaf name (label) + full path (subtitle) ──
            if item.meta_type == "path" {
                let path_text = item.full_text.trim_end_matches(['\\', '/']);
                if let Some(pos) = path_text.rfind(['\\', '/']) {
                    if pos + 1 < path_text.len() {
                        return (
                            path_text[pos + 1..].to_string(),
                            Some(item.full_text.clone()),
                        );
                    }
                }
                return (item.full_text.clone(), None);
            }
            item.full_text.clone()
        }
    };
    // Normalize whitespace in a single pass (avoid intermediate Vec allocation)
    let raw: String = {
        let mut s = String::with_capacity(raw.len());
        let mut first = true;
        for token in raw.split_whitespace() {
            if !first {
                s.push(' ');
            }
            s.push_str(token);
            first = false;
        }
        s
    };
    // Mask sensitive content (email / phone / secret) in preview
    let masked = sensitive_preview_to_text_with_types(&raw, &item.meta_type, privacy_types);
    (masked, None)
}

/// 快速窗口的一行文本。
///
/// 没有搜索词时沿用原来的省略号截断；有搜索词时改走主列表的高亮渲染器
/// （`ui::search_highlight`）：先按快速窗口的窄行宽裁到命中点附近，再逐段着色，
/// 配色也取自同一套主题令牌，两条列表的高亮因此不会各自漂移。
fn quick_line_cell(
    text: String,
    terms: &[String],
    text_color: Rgba,
    highlight_bg: Rgba,
    highlight_text: Rgba,
    font_size: f32,
    leading_context_chars: usize,
) -> Div {
    let cell = div()
        .flex_1()
        .overflow_hidden()
        .text_size(fs(font_size))
        .text_color(text_color)
        .whitespace_nowrap();
    if terms.is_empty() {
        return cell.text_ellipsis().child(text);
    }
    let preview = search_highlight::focused_window_with_leading_context(
        &text,
        terms,
        QUICK_HIGHLIGHT_CHARS,
        leading_context_chars,
    );
    cell.child(search_highlight::render_highlighted_inline(
        preview,
        terms,
        text_color,
        highlight_bg,
        highlight_text,
        font_size,
        None,
    ))
}

/// 是否展示备注行。
///
/// 备注为空时不展示；按住「显示原文」查看选中项时不展示；搜索命中内容却没命中

/// Pick a border color that contrasts with the swatch's perceived brightness.
/// Light colors get a dark border, dark colors get a light border — so the
/// swatch is always visible regardless of theme or color value.
fn color_border_for_swatch(swatch: Rgba) -> Rgba {
    // ITU-R BT.601 perceived brightness (gpui Rgba uses 0.0–1.0 floats)
    let lum = 0.299 * swatch.r + 0.587 * swatch.g + 0.114 * swatch.b;
    if lum > 0.55 {
        // Light swatch → dark semi-transparent border
        rgba(0x00000030)
    } else {
        // Dark swatch → light semi-transparent border
        rgba(0xffffff30)
    }
}

#[cfg(test)]
mod favorites_resize_tests {
    use super::normalize_quick_selection_for_rows;
    #[test]
    fn viewport_rows_follow_resize_without_losing_selection() {
        assert_eq!(normalize_quick_selection_for_rows(9, 0, 20, 10), (9, 0));
        assert_eq!(normalize_quick_selection_for_rows(9, 0, 20, 3), (9, 7));
        assert_eq!(normalize_quick_selection_for_rows(2, 7, 4, 3), (2, 2));
    }
}

#[cfg(test)]
mod tests {

    // 注意：不使用 `use super::*`——quick_paste.rs 顶层 `use gpui::*` 会带入
    // gpui 的 `test` 属性宏，与 `#[test]` 冲突导致递归展开错误。
    use super::{
        collect_quick_item_indices, compute_alt_modes, is_quick_item_available,
        normalize_quick_selection, quick_item_available_by_id, snapshot_selected_id, VISIBLE_ROWS,
    };
    use crate::core::types::FileInfo;
    use crate::core::types::{ClipboardItem, ContentType, FileData, RichData};
    use std::path::Path;

    fn make_item(
        id: i64,
        content_type: ContentType,
        image_path: &str,
        file_data: &str,
        rich_data: &str,
    ) -> ClipboardItem {
        ClipboardItem {
            id,
            content_type,
            full_text: format!("item {id}"),
            content_hash: 0x100 + id as u64,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
            image_path: image_path.to_string(),
            image_width: 0,
            image_height: 0,
            rich_data: rich_data.to_string(),
            file_data: file_data.to_string(),
            is_favorite: false,
            note: String::new(),
            source_app_name: String::new(),
            source_app_icon: String::new(),
            size: 0,
            transfer_badges: Vec::new(),
            meta_type: String::new(),
            custom_hotkey: String::new(),
            custom_hotkey_format: String::new(),
            existence_observed_at: String::new(),
        }
    }

    fn text_item(id: i64) -> ClipboardItem {
        make_item(id, ContentType::PlainText, "", "", "")
    }

    fn local_image(id: i64, path: &str) -> ClipboardItem {
        make_item(id, ContentType::Image, path, "", "")
    }

    fn remote_image(id: i64, path: &str) -> ClipboardItem {
        let rich = RichData {
            remote_host: Some("NAS01".to_string()),
            ..Default::default()
        };
        make_item(id, ContentType::Image, path, "", &rich.to_json())
    }

    fn single_file(id: i64, path: &str) -> ClipboardItem {
        let fd = FileData {
            files: vec![FileInfo {
                name: "file".to_string(),
                path: path.to_string(),
                is_dir: false,
            }],
            ..Default::default()
        };
        make_item(id, ContentType::File, "", &fd.to_json(), "")
    }

    fn multi_file(id: i64, paths: &[&str]) -> ClipboardItem {
        let fd = FileData {
            files: paths
                .iter()
                .map(|p| FileInfo {
                    name: "file".to_string(),
                    path: p.to_string(),
                    is_dir: false,
                })
                .collect(),
            ..Default::default()
        };
        make_item(id, ContentType::File, "", &fd.to_json(), "")
    }

    /// 模拟行数据管道的页内槽位：(slot, item_id)。
    fn page_slots(
        indices: &[usize],
        items: &[ClipboardItem],
        first_visible: usize,
    ) -> Vec<(usize, i64)> {
        indices
            .iter()
            .skip(first_visible)
            .take(VISIBLE_ROWS)
            .enumerate()
            .filter_map(|(slot, &source_index)| items.get(source_index).map(|it| (slot, it.id)))
            .collect()
    }

    #[test]
    fn test_filter_before_pagination_compacts_first_page() {
        let items = vec![
            text_item(1),
            text_item(2),
            local_image(3, "/missing/3.png"),
            single_file(4, "/missing/4.txt"),
            text_item(5),
            text_item(6),
            text_item(7),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        let ids: Vec<i64> = indices.iter().map(|&i| items[i].id).collect();
        assert_eq!(ids, vec![1, 2, 5, 6, 7]);
        // 第一页槽位从 0 重新编号，无空槽。
        assert_eq!(
            page_slots(&indices, &items, 0),
            vec![(0, 1), (1, 2), (2, 5), (3, 6), (4, 7)]
        );
    }

    #[test]
    fn test_compacted_sequence_paginates_without_gaps() {
        // 原始 8 条中 2、4 无效 → 6 条有效。
        let items = vec![
            text_item(1),
            local_image(2, "/missing/2.png"),
            text_item(3),
            single_file(4, "/missing/4.txt"),
            text_item(5),
            text_item(6),
            text_item(7),
            text_item(8),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        let ids: Vec<i64> = indices.iter().map(|&i| items[i].id).collect();
        assert_eq!(ids, vec![1, 3, 5, 6, 7, 8]);
        // 第二页（first_visible = 5）从第 6 个有效项开始，无重复、无跳过。
        assert_eq!(page_slots(&indices, &items, 5), vec![(0, 8)]);
    }

    #[test]
    fn test_visible_slot_maps_to_compacted_item() {
        let items = vec![
            text_item(1),
            text_item(2),
            local_image(3, "/missing/3.png"),
            single_file(4, "/missing/4.txt"),
            text_item(5),
            text_item(6),
            text_item(7),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        // 数字键 3 → 视口内槽位 2（0 基）→ 过滤后第 3 项 → 原始 ID 5。
        let source = indices[2];
        assert_eq!(items[source].id, 5);
    }

    #[test]
    fn test_all_invalid_items_produce_empty_sequence() {
        let items = vec![
            local_image(1, "/missing/1.png"),
            single_file(2, "/missing/2.txt"),
        ];
        let indices = collect_quick_item_indices(&items, |_| false);
        assert!(indices.is_empty());
        // 选中 ID 解析为 None（模拟 selected_item_id 的防御性读取）。
        let selected_id = indices
            .first()
            .and_then(|&si| items.get(si))
            .map(|it| it.id);
        assert_eq!(selected_id, None);
        // 空序列时选中位置归零。
        assert_eq!(normalize_quick_selection(0, 0, indices.len()), (0, 0));
    }

    #[test]
    fn test_existing_filter_semantics_are_preserved() {
        let items = vec![
            text_item(1),
            local_image(2, "/exists/2.png"),
            local_image(3, "/missing/3.png"),
            remote_image(4, "/missing/4.png"), // 远程缺失路径 → 保留
            local_image(5, ""),                // 空 image_path → 保留
            single_file(6, "/exists/6.txt"),
            single_file(7, "/missing/7.txt"),
            multi_file(8, &["/exists/8a.txt", "/missing/8b.txt"]), // 多文件 → 保留
            make_item(9, ContentType::File, "", "not-json", ""),   // 无法解析 file_data → 保留
        ];
        let indices = collect_quick_item_indices(&items, |p| {
            p == Path::new("/exists/2.png") || p == Path::new("/exists/6.txt")
        });
        let ids: Vec<i64> = indices.iter().map(|&i| items[i].id).collect();
        assert_eq!(ids, vec![1, 2, 4, 5, 6, 8, 9]);
        // 单条目判定与收集结果一致。
        assert!(is_quick_item_available(&items[0], |_| true)); // 文本
        assert!(!is_quick_item_available(&items[2], |_| false)); // 本地缺失图片
        assert!(is_quick_item_available(&items[3], |_| true)); // 远程缺失路径豁免
        assert!(is_quick_item_available(&items[7], |_| true)); // 多文件保留
    }

    #[test]
    fn test_selected_id_comes_from_display_snapshot_not_rebuilt_sequence() {
        // P1-1 回归保护：渲染快照 [1, 2, 3]，选中下标 1（ID 2）。
        // 渲染后更靠前的 ID 1 失效。动作若重建快照，下标 1 会映射到 ID 3（错项）；
        // 修复后基于画面快照解析出 ID 2，复验仍可用 → 粘贴 ID 2（与画面一致）。
        let items = vec![local_image(1, "/exists/1.png"), text_item(2), text_item(3)];
        // 画面快照：渲染时 ID 1 有效。
        let display = collect_quick_item_indices(&items, |_| true);
        assert_eq!(display, vec![0, 1, 2]);
        // 渲染后 ID 1 的源文件失效（无重绘）。
        let items_after = vec![local_image(1, "/missing/1.png"), text_item(2), text_item(3)];
        // 旧实现行为：重建快照后下标 1 → 原始下标 2 → ID 3（错项粘贴）。
        let rebuilt = collect_quick_item_indices(&items_after, |_| false);
        assert_eq!(rebuilt[1], 2);
        assert_eq!(items_after[rebuilt[1]].id, 3);
        // 新实现行为：画面快照解析 → ID 2，复验仍可用 → 粘贴 ID 2。
        let source = display[1];
        let id = items_after[source].id;
        assert_eq!(id, 2);
        assert!(quick_item_available_by_id(&items_after, id, |_| true));
    }

    #[test]
    fn test_invalidated_selected_item_is_rejected() {
        // 选中项自身失效：复验失败，粘贴入口应拒绝而非返回后继条目。
        let items = vec![text_item(1), single_file(2, "/missing/2.txt")];
        // 画面快照（渲染时有效）。
        let display = collect_quick_item_indices(&items, |_| true);
        assert_eq!(display.len(), 2);
        let id = items[display[1]].id;
        assert_eq!(id, 2);
        // 渲染后失效：复验拒绝。
        assert!(!quick_item_available_by_id(&items, id, |_| false));
        // ID 不存在：复验拒绝。
        assert!(!quick_item_available_by_id(&items, 999, |_| true));
    }

    #[test]
    fn test_snapshot_ids_survive_items_reorder() {
        // 9.2 回归保护：快照存 `(源下标, 稳定 ID)`，交互必须用 ID 解析条目身份。
        // 渲染时 items [1, 2, 3]，快照 (0,1),(1,2),(2,3)，选中下标 1 → ID 2。
        let snapshot = vec![(0usize, 1i64), (1, 2), (2, 3)];
        assert_eq!(snapshot_selected_id(&snapshot, 1), Some(2));
        // 渲染后列表头部插入新条目：源下标 1 现在指向 ID 1，但按 ID 仍解析到原条目 2。
        let items_after = vec![text_item(9), text_item(1), text_item(2), text_item(3)];
        let id = snapshot_selected_id(&snapshot, 1).unwrap();
        assert_eq!(id, 2);
        // 按 ID 复验仍指向原条目；旧行为（源下标直接读 items）会读到 ID 1。
        assert!(quick_item_available_by_id(&items_after, id, |_| true));
        let old_read = items_after[snapshot[1].0].id;
        assert_eq!(old_read, 1);
        assert_ne!(old_read, id);
        // 越界下标返回 None。
        assert_eq!(snapshot_selected_id(&snapshot, 5), None);
    }

    #[test]
    fn context_menu_keeps_favorite_action_after_unfavorite() {
        let mut item = text_item(42);
        item.is_favorite = true;
        let (before, _) = super::compute_advanced_actions(&item, "bitmap");
        item.is_favorite = false;
        let (after, default) = super::compute_advanced_actions(&item, "bitmap");
        assert_eq!(before, after);
        assert_eq!(after, ["default", "favorite"]);
        assert_eq!(after[(default + 1) % after.len()], "favorite");
        assert_eq!(after[(2 + after.len() - 1) % after.len()], "favorite");
    }

    #[test]
    fn advanced_action_refresh_tracks_item_through_reorder_or_removal() {
        let reordered = [(0, 42), (1, 10), (2, 11)];
        assert_eq!(super::selected_index_after_refresh(&reordered, 42, 2), 0);
        assert_eq!(super::selected_index_after_refresh(&reordered, 99, 2), 2);
        assert_eq!(
            super::selected_index_after_refresh(&reordered[..1], 99, 2),
            0
        );
        assert_eq!(super::selected_index_after_refresh(&[], 99, 2), 0);
    }

    #[test]
    fn only_image_paste_formats_are_remembered() {
        for mode in ["bitmap", "path", "ocr"] {
            assert_eq!(super::remembered_image_paste_mode(mode), Some(mode));
        }
        for mode in [
            "favorite",
            "delete",
            "confirm_delete",
            "default",
            "file_path",
            "rgb",
            "hex",
        ] {
            assert_eq!(super::remembered_image_paste_mode(mode), None);
        }
    }

    #[test]
    fn test_compute_alt_modes_for_item_types() {
        // 图片：默认模式来自设置，模式列表固定。
        let image = local_image(1, "/exists/1.png");
        let (modes, index, mode) = compute_alt_modes(&image, "ocr").unwrap();
        assert_eq!(modes, vec!["bitmap", "path", "ocr"]);
        assert_eq!((index, mode.as_str()), (2, "ocr"));
        // 未知默认模式回退到第一个。
        assert_eq!(compute_alt_modes(&image, "nope").unwrap().0[0], "bitmap");
        // 单文件。
        let file = single_file(2, "/exists/2.txt");
        assert_eq!(
            compute_alt_modes(&file, "bitmap"),
            Some((vec!["file_path".to_string()], 0, "file_path".to_string()))
        );
        // 颜色：hex 文本 → rgb，非 hex → hex。
        let mut c = make_item(3, ContentType::PlainText, "", "", "");
        c.meta_type = "color".to_string();
        c.full_text = "#ff0000".to_string();
        assert_eq!(compute_alt_modes(&c, "bitmap").unwrap().0, vec!["rgb"]);
        c.full_text = "red".to_string();
        assert_eq!(compute_alt_modes(&c, "bitmap").unwrap().0, vec!["hex"]);
        // 文本等无高级模式。
        assert_eq!(compute_alt_modes(&text_item(4), "bitmap"), None);
    }

    #[test]
    fn test_selection_normalizes_after_count_shrinks() {
        // 可用数量为 0 → 归零。
        assert_eq!(normalize_quick_selection(2, 3, 0), (0, 0));
        // 选中越界 → 收缩到最后一个有效条目。
        assert_eq!(normalize_quick_selection(7, 0, 5), (4, 0));
        // 视口起点越界 → 收缩到最后一个有效页面起点。
        assert_eq!(normalize_quick_selection(6, 20, 7), (6, 5));
        // 选中在视口下方 → 视口跟随下移保证可见。
        assert_eq!(normalize_quick_selection(5, 0, 7), (5, 1));
        // 选中在视口上方 → 视口跟随上移。
        assert_eq!(normalize_quick_selection(2, 4, 7), (2, 2));
    }
}
