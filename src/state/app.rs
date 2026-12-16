//! --- Application-wide state entity. ---
//!
//! --- `AppState` is the root entity that holds all shared application data. ---
//! It is created once at startup and passed to all UI components via GPUI's
//! --- entity subscription/observation mechanism. ---

use crate::core::db::Database;
use crate::core::filters::ClipboardFilters;
use crate::core::html_text;
use crate::core::i18n_keys::I18nKey;
use crate::core::settings::AppSettings;
use crate::core::transfer_types::{
    TRANSFER_STATUS_CLOUD_UID, TRANSFER_STATUS_DOWNLOADING_UID, TRANSFER_STATUS_LOCAL_UID,
    TRANSFER_STATUS_PINNED_UID, TRANSFER_STATUS_RETENTION_UID,
};
use crate::core::types::ClipboardItem;
use crate::core::types::ContentType;
use crate::core::types::FileData;
use crate::core::types::RichData;
use crate::core::types::TransferBadge;

use crate::state::sync::SyncState;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

const HISTORY_PAGE_SIZE: usize = 50;

#[derive(Clone, PartialEq, Eq)]
struct HistoryQuery {
    filters: ClipboardFilters,
    created: bool,
    favorites_first: bool,
    foreign_paths: bool,
    max_items: u32,
}
struct HistoryPaging {
    batch: usize,
    limit: usize,
    offset: usize,
    more: bool,
    generation: u64,
    query: Option<HistoryQuery>,
    data_revision: Option<(i64, u64)>,
}
impl Default for HistoryPaging {
    fn default() -> Self {
        Self { batch: HISTORY_PAGE_SIZE, limit: HISTORY_PAGE_SIZE, offset: 0,
            more: false, generation: 0, query: None, data_revision: None }
    }
}

const KEYWORD_SEARCH_PAGE_SIZE: usize = 128;
const KEYWORD_SEARCH_MIN_SCAN_LIMIT: usize = 1_000;
const KEYWORD_SEARCH_MAX_SCAN_LIMIT: usize = 10_000;
const KEYWORD_SEARCH_SCAN_MULTIPLIER: usize = 8;
/// A keyword filter that blocks the UI thread longer than this is logged with
/// its keyword and result count. The panel is unresponsive while it runs, so a
/// future "the window froze while searching" report can be checked against the
/// log instead of reproduced.
const KEYWORD_SEARCH_SLOW_LOG: std::time::Duration = std::time::Duration::from_millis(100);
const LIST_FULL_TEXT_LIMIT: usize = 8192;
const LIST_RICH_HTML_LIMIT: usize = 4096;
const LIST_RICH_AUX_LIMIT: usize = 2048;
const LIST_NOTE_LIMIT: usize = 2048;

/// `editing_item_id` value while the editor is composing an entry that does
/// not exist in the database yet. Real ids are positive; `-1` means "not
/// editing".
pub const NEW_ITEM_ID: i64 = 0;

/// How many mirrored files stay watched. Bounds the per-tick stat work the
/// poll loop does for external edits.
const EXTERNAL_EDITOR_MAX_TARGETS: usize = 8;
/// Mirror files larger than this are not read back: the read runs on the GPUI
/// thread, and a file of that size would be felt as a hitch.
const EXTERNAL_EDITOR_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// A text entry mirrored to a file an external editor has open.
struct ExternalEditorTarget {
    item_id: i64,
    path: std::path::PathBuf,
    /// Hash of the bytes Clippi last wrote or last applied; a file that hashes
    /// the same has nothing new in it.
    written_hash: u64,
    /// Database content hash observed when the mirror was last in sync.
    /// HTML entries can hash their visible text while the mirror holds markup.
    item_hash: u64,
    /// Length and mtime as of that write — the cheap check the poll compares
    /// against, so the file is only read when it actually changed.
    seen_len: u64,
    seen_modified: Option<std::time::SystemTime>,
}

/// Blank item handed to the edit panel for a new entry. Only `display_kind()`
/// and the preview key read it — `save_new_item` builds the row that is
/// actually persisted.
fn empty_editor_item() -> ClipboardItem {
    let now = chrono::Utc::now();
    ClipboardItem {
        id: NEW_ITEM_ID,
        content_type: ContentType::PlainText,
        full_text: String::new(),
        content_hash: 0,
        created_at: now,
        updated_at: now,
        image_path: String::new(),
        image_width: 0,
        image_height: 0,
        rich_data: String::new(),
        file_data: String::new(),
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

/// One page of keyword candidates. `exhausted` tracks the raw database page
/// independently of the filtered `matches`, so a page whose candidates were
/// all filtered out still advances the scan instead of being mistaken for
/// the end of data.
struct KeywordPage {
    /// Whether the raw database candidate page was empty (candidate data
    /// exhausted).
    exhausted: bool,
    /// Items that passed foreign-path and keyword filtering, in page order.
    matches: Vec<ClipboardItem>,
}

/// Root application state entity.
///
/// Held in an `Entity<AppState>` by the root view. Child views access it
/// via `cx.read_entity()` / `cx.update_entity()` or through observation.
pub struct AppState {
    /// Persisted settings (TOML-backed)
    pub settings: AppSettings,
    /// SQLite database
    pub db: Database,
    /// Clipboard items loaded from DB
    pub items: Vec<ClipboardItem>,
    /// Only the displayed main panel keeps the history list resident.
    main_window_visible: bool,
    history_paging: HistoryPaging,
    pub source_app_names: Vec<String>,
    pub source_app_icons: std::collections::HashMap<String, std::path::PathBuf>,
    /// In-memory image placeholders awaiting background persistence.
    /// Not persisted; consumed by the list view for immediate feedback.
    pub pending_images: Vec<crate::core::types::PendingImageView>,
    /// All tags loaded from DB
    /// Active filter state
    pub filters: ClipboardFilters,
    /// Independent type, tag and source filters for the favorites panel.

    /// Favorites-panel results, independent of the main history search.
    quick_items: Vec<ClipboardItem>,
    quick_keyword: String,
    /// Whether the quick popup is on screen.
    ///
    /// The popup keeps its own page only while its filters are separate, and
    /// `reload_items()` used to rebuild that page on every keystroke — a full
    /// second list query for a window the user was not even looking at. The
    /// popup reloads itself whenever it opens (`WindowManager::show_quick_window`),
    /// so a hidden page can stay stale and the rebuild is skipped.
    pub quick_window_visible: bool,
    /// Whether any persisted item currently has a custom hotkey.
    pub has_hotkey_items: bool,
    /// Whether any persisted item is currently favorited.
    pub has_favorite_items: bool,
    /// Number of non-transfer clipboard rows affected by "clear data".
    pub clearable_history_count: u32,
    /// Whether the "clear data" dialog includes favorites, tagged items, and
    /// noted items in the deletion. All three are kept by default.
    pub clear_data_include_favorites: bool,
    pub clear_data_include_noted: bool,
    /// Row count the "clear data" dialog reports for the current selection.
    pub clear_data_deletable_count: u32,
    /// Whether remote transfer station files exist (controls titlebar button visibility).
    pub has_transfer_files: bool,
    /// Whether the transfer station filter/view is active.
    pub transfer_filter_active: bool,
    /// Local file/folder card library; independent of remote transfers.
    pub file_station_visible: bool,
    pub continuous_copy: crate::core::copy_queue::CopyQueue<ClipboardItem>,
    pub copied_previews: std::collections::VecDeque<crate::core::types::ClipboardItem>,
    /// Resolved transfer entries (manifest entries with is_local status).
    /// Populated when `transfer_filter_active` is true, cleared when false.
    pub transfer_entries: Vec<crate::core::transfer_types::ResolvedEntry>,
    /// Commands consumed by the background transfer runtime.
    pub pending_transfer_commands: VecDeque<crate::services::transfer_station::TransferCommand>,
    /// Hashes of cloud entries queued for or currently being downloaded.
    /// Used to render per-entry progress feedback and suppress duplicate jobs.
    pub pending_transfer_downloads: HashSet<String>,
    /// Hashes with an in-flight pin/unpin command; duplicate clicks are ignored
    /// until the command completes (success or failure) and the hash is removed.
    pub pending_transfer_pin_updates: HashSet<String>,
    /// Source paths queued for or currently being uploaded.
    pub pending_transfer_uploads: HashSet<String>,
    /// Whether a transfer worker is currently running.
    pub transfer_busy: bool,
    /// Whether the active transfer worker is pulling the remote manifest.
    pub transfer_refreshing: bool,
    /// Currently selected item IDs (for batch operations)
    pub selected_ids: Vec<i64>,
    /// Clipboard item editing state for the GPUI edit panel.
    pub editing_item_id: i64,
    pub editing_item: Option<ClipboardItem>,
    /// True while the editor composes a brand-new entry (`editing_item_id ==
    /// NEW_ITEM_ID`) that has no database row yet.
    pub editing_is_new: bool,
    /// Monotonic id of the current edit session, bumped every time the editor
    /// opens. The edit panel reloads its input from this counter instead of the
    /// item id, so cancelling and re-opening the *same* item — or starting
    /// another new entry — still resets the editor content.
    pub edit_session: u64,
    /// Shared with clipboard listener — set true during batch paste
    /// to prevent recording intermediate writes (newline separators).
    pub batch_pasting: Arc<AtomicBool>,
    /// Shared with clipboard listener — set true before writing OCR/color
    /// conversion text to clipboard. The listener skips one cycle and
    /// updates the baseline sequence number so the internal write is never
    /// detected as a new history entry (unlike batch_pasting which only
    /// provides a time window).
    pub skip_next: Arc<AtomicBool>,
    /// Shared with SyncManager — true when local data has changed.
    /// [FUTURE] When SyncManager is migrated to GPUI, pass this Arc to
    /// SyncManager::new() so it can detect local changes and trigger sync
    /// cycles. Tombstone recording (record_item_deletion, record_unfavorite,
    /// remove_unfavorite) is already handled in the data mutation methods
    /// below — SyncManager only needs to observe this flag.
    pub sync_dirty: Arc<AtomicBool>,
    pub bitmap_paste_finished: Arc<AtomicBool>,
    /// Set by a background task that wrote to the database behind the list's
    /// back (for example a fetched link title), consumed by the clipboard poll
    /// so the change reaches the UI without a full capture cycle.
    pub needs_reload: Arc<AtomicBool>,
    /// IDs touched by successful usage updates (copy/paste) since the list
    /// last consumed them. Accumulated so background hotkey paths cannot
    /// overwrite an earlier pending update.
    last_usage_touched_ids: Vec<i64>,
    /// Content changed while processing a usage action (for example, OCR was
    /// cached). The list must perform one full sync instead of copying only
    /// `updated_at`.
    usage_sync_requires_full_reload: bool,
    /// Item IDs whose custom hotkeys need unregistering (consumed by WindowManager poll).
    pub pending_hotkey_unregister: Vec<i64>,
    /// Text entries currently mirrored to a file that an external editor has
    /// open. Polled by the WindowManager loop so a save outside Clippi comes
    /// back into the entry.
    external_editor_targets: Vec<ExternalEditorTarget>,
    pub toast_message: Option<String>,
    /// true = warning (red), false = info (green).
    pub toast_is_warning: bool,
    /// Foreground app info (updated by WindowManager poll loop, consumed by hotkey settings tab).
    pub foreground_app_name: String,
    pub foreground_window_title: String,
    /// Base64-encoded PNG icon of the current foreground app.
    pub foreground_app_icon_base64: String,
    /// Whether a hotkey recording is in progress (set by settings UI, cleared by WM poll).
    pub hotkey_recording: bool,
    /// Whether a quick-window hotkey recording is in progress.
    pub recording_quick_hotkey: bool,
    /// Whether a paste-plain hotkey recording is in progress.
    pub recording_paste_plain_hotkey: bool,
    /// Modifier-less key waiting for single-click confirmation or a second press.
    pub pending_single_hotkey: Option<String>,
    /// GPUI-facing sync status and backend snapshots.
    pub sync: SyncState,
}

/// Whether an item renders through the HTML branch of `display_kind()`.
///
/// `display_kind()` parses `rich_data`; the keyword filter already parses the
/// payload once per row, so it derives the same decision from that parse
/// instead of parsing a second time.
fn item_is_html_display(item: &ClipboardItem, rich: Option<&RichData>) -> bool {
    match item.meta_type.as_str() {
        "html" => true,
        "markdown" | "rtf" | "email" | "phone" | "link" | "path" | "color" | "secret" => false,
        _ => {
            item.content_type == ContentType::RichText
                && rich
                    .and_then(|rich| rich.html.as_deref())
                    .is_some_and(|html| !html.trim().is_empty())
        }
    }
}

/// Whether `item` matches every keyword term (AND semantics) — the same
/// predicate the clipboard list search applies, shared with the quick paste
/// popup so both searches can never drift apart.
pub(crate) fn item_matches_keywords(
    item: &crate::core::types::ClipboardItem,
    keywords: &[String],
) -> bool {
    if keywords.is_empty() {
        return true;
    }
    let terms = crate::core::search::normalize_terms(keywords);
    // A term that normalizes to nothing matches nothing (AND semantics).
    if terms.len() != keywords.len() {
        return false;
    }
    item_matches_normalized_terms(item, &terms)
}

/// [`item_matches_keywords`] for terms the caller already normalized.
///
/// This is the per-row hot path: every candidate text is prepared once per row
/// and then reused by every term. The previous implementation re-parsed
/// `rich_data` (twice: once through `display_kind()` and once explicitly) and
/// re-extracted the visible HTML text for each term, which is what made a
/// keyword scan over large rich entries cost hundreds of milliseconds.
fn item_matches_normalized_terms(item: &ClipboardItem, terms: &[String]) -> bool {
    // One payload parse for the whole row.
    let rich = if item.rich_data.is_empty() {
        None
    } else {
        Some(RichData::from_json(&item.rich_data))
    };

    // HTML entries match their visible text; every other kind matches the
    // stored text directly. Prepared once per row, not once per term.
    let full_visible = if item_is_html_display(item, rich.as_ref()) {
        Some(html_text::visible_text(&item.full_text))
    } else {
        None
    };
    let full_field =
        crate::core::search::TextField::new(full_visible.as_deref().unwrap_or(&item.full_text));

    // The HTML payload's visible text is the expensive field: materialize it
    // only when a term gets past `full_text`, and keep it for the later terms.
    let html_source = rich.as_ref().and_then(|rich| rich.html.as_deref());
    let mut html_field: Option<crate::core::search::TextField<'_>> = None;

    let mut rich_fields: Vec<crate::core::search::TextField<'_>> = Vec::new();
    if let Some(rich) = rich.as_ref() {
        for text in [
            rich.rtf.as_deref(),
            rich.ocr_text.as_deref(),
            rich.qr_text.as_deref(),
            rich.page_title.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !text.is_empty() {
                rich_fields.push(crate::core::search::TextField::new(text));
            }
        }
    }

    let note_field =
        (!item.note.is_empty()).then(|| crate::core::search::TextField::new(item.note.as_str()));

    terms.iter().all(|term| {
        if full_field.matches(term) {
            return true;
        }
        if let Some(source) = html_source {
            let field = html_field.get_or_insert_with(|| {
                crate::core::search::TextField::new(html_text::visible_text(source))
            });
            if field.matches(term) {
                return true;
            }
        }
        if rich_fields.iter().any(|field| field.matches(term)) {
            return true;
        }
        if note_field.as_ref().is_some_and(|field| field.matches(term)) {
            return true;
        }
        false
    })
}

fn truncate_chars(text: &mut String, limit: usize) {
    if let Some((idx, _)) = text.char_indices().nth(limit) {
        text.truncate(idx);
    }
}

fn truncated_owned(text: String, limit: usize) -> String {
    let mut text = text;
    truncate_chars(&mut text, limit);
    text
}

fn item_can_be_merged(item: &ClipboardItem) -> bool {
    matches!(
        item.content_type,
        ContentType::PlainText | ContentType::RichText
    ) && !item.full_text.is_empty()
}

fn shrink_item_for_list(item: &mut ClipboardItem) {
    truncate_chars(&mut item.full_text, LIST_FULL_TEXT_LIMIT);
    truncate_chars(&mut item.note, LIST_NOTE_LIMIT);

    if item.rich_data.is_empty() {
        return;
    }

    let rich = RichData::from_json(&item.rich_data);
    let preview = RichData {
        has_links: rich.has_links,
        html: rich
            .html
            .filter(|text| !text.is_empty())
            .map(|text| html_text::preview_html(&text, LIST_RICH_HTML_LIMIT)),
        rtf: rich
            .rtf
            .filter(|text| !text.is_empty())
            .map(|text| truncated_owned(text, LIST_RICH_HTML_LIMIT)),
        ocr_text: rich
            .ocr_text
            .filter(|text| !text.is_empty())
            .map(|text| truncated_owned(text, LIST_RICH_AUX_LIMIT)),
        qr_text: rich
            .qr_text
            .filter(|text| !text.is_empty())
            .map(|text| truncated_owned(text, LIST_RICH_AUX_LIMIT)),
        page_title: rich
            .page_title
            .filter(|text| !text.is_empty())
            .map(|text| truncated_owned(text, LIST_RICH_AUX_LIMIT)),
        drive_label: rich
            .drive_label
            .filter(|text| !text.is_empty())
            .map(|text| truncated_owned(text, LIST_RICH_AUX_LIMIT)),
        remote_host: rich
            .remote_host
            .filter(|text| !text.is_empty())
            .map(|text| truncated_owned(text, LIST_RICH_AUX_LIMIT)),
    };
    item.rich_data = preview.to_json();
}

/// Stable reorder for usage-time updates, mirroring the database sort.
/// `created_at` ordering keeps positions; favorites-first keyword searches
/// reorder only inside each favorite group (all favorites lead the list).
fn reorder_by_usage(items: &mut [ClipboardItem], sort_by_created: bool, favorites_first: bool) {
    if sort_by_created || items.is_empty() {
        return;
    }
    if favorites_first {
        let split = items
            .iter()
            .position(|item| !item.is_favorite)
            .unwrap_or(items.len());
        items[..split].sort_by_key(|item| std::cmp::Reverse(item.updated_at));
        items[split..].sort_by_key(|item| std::cmp::Reverse(item.updated_at));
    } else {
        items.sort_by_key(|item| std::cmp::Reverse(item.updated_at));
    }
}

/// Deduplicate ids preserving first-occurrence order.
fn dedupe_ids(ids: &[i64]) -> Vec<i64> {
    let mut seen = std::collections::HashSet::new();
    ids.iter().copied().filter(|id| seen.insert(*id)).collect()
}

/// Local favorites order uses content hashes so database IDs can change safely.
fn sort_favorites(
    items: &mut [ClipboardItem],
    mode: crate::core::settings::FavoritesSort,
    order: &[String],
) {
    use crate::core::settings::FavoritesSort;
    match mode {
        FavoritesSort::Manual => {
            let ranks: std::collections::HashMap<_, _> = order
                .iter()
                .enumerate()
                .map(|(i, key)| (key.as_str(), i))
                .collect();
            items.sort_by_key(|item| {
                (
                    ranks
                        .get(item.content_hash.to_string().as_str())
                        .copied()
                        .unwrap_or(usize::MAX),
                    std::cmp::Reverse(item.updated_at),
                    item.id,
                )
            });
        }
        FavoritesSort::Time => {
            items.sort_by_key(|item| (std::cmp::Reverse(item.updated_at), item.id))
        }
        FavoritesSort::Name => items.sort_by_cached_key(|item| {
            let files = FileData::from_json(&item.file_data);
            let name = files
                .files
                .first()
                .map(|file| file.name.as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| item.full_text.lines().next().unwrap_or(""));
            (name.trim().to_lowercase(), item.id)
        }),
    }
}

impl AppState {
    /// Privacy choices affect previews only; persisted clipboard contents remain intact.
    pub fn toggle_privacy_protection_type(&mut self, kind: &str) {
        if !["secret", "phone", "email", "link"].contains(&kind) {
            return;
        }
        let types = &mut self.settings.privacy_protection_types;
        if types.iter().any(|value| value == kind) {
            types.retain(|value| value != kind);
        } else {
            types.push(kind.to_string());
        }
        self.settings.save();
    }

    /// Open the database and load initial data.
    pub fn new(settings: AppSettings, main_window_visible: bool) -> Self {
        let db_path = settings.resolve_db_path();
        crate::core::paths::init_images_dir(&settings.db_path);
        let db = Database::open(&db_path.to_string_lossy())
            .unwrap_or_else(|e| panic!("Failed to open database at {db_path:?}: {e}"));
        // Startup cleanup is deferred to the first WindowManager poll tick
        // which checks cleanup_last_date / retention_cleanup_last_date and
        // schedules the work on a background thread.
        let initial_cleanup_dirty = false;

        let sync = SyncState::from_settings(&settings);
        let stats = db.load_titlebar_stats().unwrap_or_else(|e| {
            log::error!("Failed to load titlebar stats: {e}");
            crate::core::db::TitlebarStats::default()
        });

        let mut state = Self {
            source_app_icons: Default::default(),
            source_app_names: Vec::new(),
            settings,
            db,
            items: Vec::new(),
            main_window_visible,
            history_paging: HistoryPaging::default(),
            pending_images: Vec::new(),
            filters: ClipboardFilters::default(),

            quick_items: Vec::new(),
            quick_keyword: String::new(),
            quick_window_visible: false,

            last_usage_touched_ids: Vec::new(),
            usage_sync_requires_full_reload: false,
            has_hotkey_items: stats.has_hotkey_items,
            has_favorite_items: stats.has_favorite_items,
            clearable_history_count: stats.clearable_history_count,
            clear_data_include_favorites: false,
            clear_data_include_noted: false,
            clear_data_deletable_count: 0,
            has_transfer_files: false,
            transfer_filter_active: false,
            file_station_visible: false,
            continuous_copy: Default::default(),
            copied_previews: std::collections::VecDeque::new(),
            transfer_entries: Vec::new(),
            pending_transfer_commands: VecDeque::new(),
            pending_transfer_downloads: HashSet::new(),
            pending_transfer_pin_updates: HashSet::new(),
            pending_transfer_uploads: HashSet::new(),
            transfer_busy: false,
            transfer_refreshing: false,
            selected_ids: Vec::new(),
            editing_item_id: -1,
            editing_item: None,
            editing_is_new: false,
            edit_session: 0,
            batch_pasting: Arc::new(AtomicBool::new(false)),
            skip_next: Arc::new(AtomicBool::new(false)),
            sync_dirty: Arc::new(AtomicBool::new(initial_cleanup_dirty)),
            needs_reload: Arc::new(AtomicBool::new(false)),
            pending_hotkey_unregister: Vec::new(),
            external_editor_targets: Vec::new(),
            bitmap_paste_finished: Arc::new(AtomicBool::new(false)),
            toast_message: None,
            toast_is_warning: false,
            foreground_app_name: String::new(),
            foreground_window_title: String::new(),
            foreground_app_icon_base64: String::new(),
            hotkey_recording: false,
            recording_quick_hotkey: false,
            recording_paste_plain_hotkey: false,
            pending_single_hotkey: None,
            sync,
        };
        if main_window_visible { state.reload_items(); }
        state
    }

    /// Check whether a mutation on this item should mark sync as dirty.
    ///
    /// File items are never synced. Image items are synced only when image
    /// sync is enabled. In favorites-only mode, only favorite items trigger
    /// sync cycles.
    pub fn should_mark_sync_dirty(&self, item: &ClipboardItem) -> bool {
        crate::core::sync_scope::item_in_sync_scope(
            item.content_type,
            item.is_favorite,
            self.settings.sync_include_images,
            self.settings.sync_favorites_only,
        )
    }

    fn refresh_titlebar_filter_availability(&mut self) {
        match self.db.load_titlebar_stats() {
            Ok(stats) => {
                self.has_hotkey_items = stats.has_hotkey_items;
                self.has_favorite_items = stats.has_favorite_items;
                self.clearable_history_count = stats.clearable_history_count;
            }
            Err(e) => log::error!("Failed to refresh titlebar stats: {e}"),
        }
    }

    fn refresh_source_apps(&mut self) {
        if self.settings.show_source_app_filter() {
            match self.db.source_app_icon_paths() {
                Ok(icons) => self.source_app_icons = icons,
                Err(error) => log::error!("Failed to load source app icons: {error}"),
            }
            match self.db.source_app_names() {
                Ok(names) => self.source_app_names = names,
                Err(error) => log::error!("Failed to load source apps: {error}"),
            }
        } else {
            self.filters.clear_source_apps();
        }
    }

    fn history_query(&self) -> HistoryQuery {
        HistoryQuery { filters: self.filters.clone(), created: self.settings.sort_by_created,
            favorites_first: self.settings.search_favorites_first,
            foreign_paths: self.settings.filter_foreign_paths, max_items: self.settings.max_items }
    }

    fn reset_history_paging(&mut self) {
        self.history_paging.limit = self.history_paging.batch;
        self.history_paging.offset = 0;
        self.history_paging.more = false;
        self.history_paging.query = None;
        self.history_paging.generation = self.history_paging.generation.wrapping_add(1);
    }

    fn history_item_allowed(&self, item: &ClipboardItem) -> bool {
        (item.content_type != ContentType::File || !FileData::from_json(&item.file_data).is_transfer())
            && (!self.settings.filter_foreign_paths || item.meta_type != "path"
                || crate::core::types::path_is_native(&item.full_text))
    }

    /// The raw offset advances even through pages containing only excluded paths.
    fn history_page(&self, limit: usize, mut offset: usize)
        -> rusqlite::Result<(Vec<ClipboardItem>, usize, bool)> {
        let mut items = Vec::new();
        let cap = i64::MAX as usize;
        let mut exhausted = false;
        while items.len() < limit && offset < cap {
            let take = HISTORY_PAGE_SIZE.min(limit - items.len()).min(cap - offset);
            let mut page = if offset == 0 {
                self.db.load_filtered_list(&self.filters, take, self.order_by())?
            } else {
                self.db.load_filtered_list_page(&self.filters, take, offset, self.order_by())?
            };
            let count = page.len();
            offset += count;
            page.retain(|item| self.history_item_allowed(item));
            items.extend(page);
            if count < take { exhausted = true; break; }
        }
        Ok((items, offset, !exhausted && offset < cap))
    }

    pub fn history_page_token(&self) -> Option<u64> {
        (self.main_window_visible && !self.transfer_filter_active && self.history_paging.more)
            .then_some(self.history_paging.generation)
    }

    pub fn load_more_history(&mut self, token: u64) -> bool {
        if self.history_page_token() != Some(token) { return false; }
        let query = self.history_query();
        if self.history_paging.query.as_ref() != Some(&query) {
            self.reload_items();
            return true;
        }
        let previous = self.items.len();
        self.history_paging.limit = self.history_paging.limit
            .saturating_add(self.history_paging.batch);
        // Search keeps its existing full-content matching/favorites-first rules.
        // A changed database rebuilds the loaded prefix before using offsets.
        if self.filters.has_keyword() || self.db.data_revision().ok() != self.history_paging.data_revision {
            self.reload_items();
            return self.items.len() != previous;
        }
        match self.history_page(self.history_paging.batch, self.history_paging.offset) {
            Ok((items, offset, more)) => {
                let mut seen: HashSet<i64> = self.items.iter().map(|item| item.id).collect();
                self.items.extend(items.into_iter().filter(|item| seen.insert(item.id)));
                self.history_paging.offset = offset;
                self.history_paging.more = more;
                self.history_paging.generation = self.history_paging.generation.wrapping_add(1);
            }
            Err(error) => {
                self.history_paging.more = false;
                log::error!("Failed to load next history page: {error}");
            }
        }
        self.items.len() != previous
    }

    /// Reload items from database with current filters.
    ///
    /// This runs on the UI thread for every keystroke, on every summon and on
    /// every background reload, so the per-call work is kept to what the
    /// current window can actually show and a slow pass leaves a log line.
    pub fn reload_items(&mut self) {
        if !self.main_window_visible {
            // Retain only a dirty marker while both panels are hidden. A visible
            // favorites panel refreshes its own page, never the whole history.
            self.needs_reload.store(!self.quick_window_visible, Ordering::SeqCst);
            if self.quick_window_visible { self.reload_quick_items(); }
            return;
        }
        let query = self.history_query();
        if self.history_paging.query.as_ref() != Some(&query) {
            self.reset_history_paging();
            self.history_paging.query = Some(query);
        }
        self.history_paging.generation = self.history_paging.generation.wrapping_add(1);
        let started = Instant::now();
        // A full reload satisfies any background "the list needs refreshing"
        // signal. Clearing it here keeps a reload deferred while the windows
        // were hidden from turning into a second reload right after a show.
        self.needs_reload.store(false, Ordering::SeqCst);
        let source_started = Instant::now();
        self.refresh_source_apps();
        let source_apps = source_started.elapsed();
        self.history_paging.query = Some(self.history_query());
        let limit = if self.filters.has_keyword() { self.history_paging.limit.min(self.query_limit()) } else { self.history_paging.limit };
        let result = if self.filters.has_keyword() {
            self.load_keyword_filtered_items(&self.filters).map(|items| {
                self.history_paging.more = items.len() >= limit && limit < self.query_limit();
                items
            })
        } else {
            self.history_page(limit, 0).map(|(items, offset, more)| {
                self.history_paging.offset = offset;
                self.history_paging.more = more;
                items
            })
        };
        self.history_paging.data_revision = self.db.data_revision().ok();

        let keyword_filtered = self.filters.has_keyword();

        match result {
            Ok(mut items) => {
                let keywords = self.filters.keyword_terms();
                if !keyword_filtered && !keywords.is_empty() {
                    items.retain(|item| item_matches_keywords(item, &keywords));
                }
                // Hide non-native platform paths when the setting is enabled.
                if self.settings.filter_foreign_paths {
                    items.retain(|item| {
                        if item.meta_type == "path" {
                            crate::core::types::path_is_native(&item.full_text)
                        } else {
                            true
                        }
                    });
                }
                self.items = items;
            }
            Err(e) => {
                self.history_paging.more = false;
                log::error!("Failed to reload items: {e}");
            }
        }
        let titlebar_started = Instant::now();
        self.refresh_titlebar_filter_availability();
        let titlebar = titlebar_started.elapsed();
        // Whenever the popup does not render the main list as it is, it renders
        // a page of its own, and every reason to reload here — a fresh capture, a
        // periodic cleanup, an edit — applies to that page as well. A hidden
        // popup, however, rebuilds that page when it next opens, so reloading it
        // here would query a second full page for a window nobody is looking at
        // (a cost every keyword keystroke used to pay, because an active
        // keyword always ends the "shared page" mode).
        let quick_started = Instant::now();
        let quick_page_skipped = if self.quick_window_visible {
            self.quick_items = self.load_quick_items();
            false
        } else {
            true
        };
        let quick_page = quick_started.elapsed();

        let elapsed = started.elapsed();
        if elapsed >= KEYWORD_SEARCH_SLOW_LOG {
            log::info!(
                "reload: {}ms items={} keyword_terms={} source_apps={}ms titlebar={}ms quick_page={}ms quick_skipped={}",
                elapsed.as_millis(),
                self.items.len(),
                self.filters.keyword_terms().len(),
                source_apps.as_millis(),
                titlebar.as_millis(),
                quick_page.as_millis(),
                quick_page_skipped
            );
        }
    }

    /// Independent favorites-panel filters.

    /// The favorites panel’s filtered items.
    pub fn quick_items(&self) -> &[ClipboardItem] {
        &self.quick_items
    }

    /// Refresh what the quick popup shows when it comes up.
    ///
    /// `reload_items` already keeps the popup's own page current for everything
    /// that happens while the main window is up — a fresh capture, a delete, an
    /// edit — so this is the safety net for anything that reached the database
    /// without going through the main list.
    pub fn reload_quick_items(&mut self) {
        self.quick_items = self.load_quick_items();
    }

    pub fn import_favorites(
        &mut self,
        items: Vec<crate::core::types::ClipboardItem>,
    ) -> Result<usize, String> {
        let mut count = 0;
        for mut item in items {
            crate::services::favorites::classify_bookmark(&mut item);
            let existing = self
                .db
                .get_by_hash(item.content_hash)
                .map_err(|error| error.to_string())?;
            if existing.is_none() || item.meta_type == "path" {
                self.db.upsert(&item).map_err(|error| error.to_string())?;
            }
            let saved = self
                .db
                .get_by_hash(item.content_hash)
                .map_err(|error| error.to_string())?
                .ok_or("收藏保存失败")?;
            if saved.note.is_empty() && !item.note.is_empty() {
                self.db
                    .update_note(saved.id, &item.note)
                    .map_err(|error| error.to_string())?;
            }
            let mut rich = RichData::from_json(&saved.rich_data);
            let incoming = RichData::from_json(&item.rich_data);
            if rich.page_title.as_deref().is_none_or(str::is_empty) && incoming.page_title.is_some()
            {
                rich.page_title = incoming.page_title;
                self.db
                    .update_rich_data(saved.id, &rich.to_json())
                    .map_err(|error| error.to_string())?;
            }
            self.db
                .set_favorite(saved.id, true)
                .map_err(|error| error.to_string())?;
            self.db
                .remove_unfavorite(item.content_hash)
                .map_err(|error| error.to_string())?;
            self.db
                .remove_item_tombstone(item.content_hash)
                .map_err(|error| error.to_string())?;
            if item.meta_type == "link" {
                crate::services::url_assets::spawn_favorite_metadata(
                    item.full_text.clone(),
                    item.content_hash,
                    self.settings.db_path.clone(),
                    self.needs_reload.clone(),
                    self.sync_dirty.clone(),
                );
            }
            count += 1;
        }
        self.sync_dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.reload_items();
        self.reload_quick_items();
        Ok(count)
    }

    /// The popup's own filtered page.
    ///
    /// The popup has its own keyword and no hotkeys-only control. Keyword
    /// searches check full content before sorting all matching favorites.
    fn load_quick_items(&self) -> Vec<ClipboardItem> {
        let mut filters = ClipboardFilters::default();
        if !filters.is_favorites_active() {
            filters.toggle_favorites_only();
        }
        filters.clear_hotkeys_only();
        let terms = crate::core::search::normalize_terms(
            &crate::core::search::split_keyword_terms(&self.quick_keyword),
        );
        filters.set_keyword("");
        // Sort the entire favorites set before presenting a page, including
        // matches beyond the ordinary history limit.
        let result = if terms.is_empty() {
            self.db.load_filtered_list(&filters, i32::MAX as usize, "updated_at")
        } else {
            self.db.load_filtered(&filters, i32::MAX as usize, "updated_at")
        };
        match result {
            Ok(mut items) => {
                items.retain(|item| item_matches_normalized_terms(item, &terms));
                sort_favorites(
                    &mut items,
                    self.settings.favorites_sort,
                    &self.settings.favorites_order,
                );
                if self.settings.filter_foreign_paths {
                    items.retain(|item| {
                        item.meta_type != "path"
                            || crate::core::types::path_is_native(&item.full_text)
                    });
                }
                for item in &mut items {
                    shrink_item_for_list(item);
                }
                items
            }
            Err(e) => {
                log::error!("Failed to reload quick window items: {e}");
                Vec::new()
            }
        }
    }

    pub fn set_favorites_sort(&mut self, sort: crate::core::settings::FavoritesSort) {
        self.settings.favorites_sort = sort;
        self.settings.save();
        self.quick_items = self.load_quick_items();
    }

    pub fn reorder_favorite(&mut self, source_id: i64, target_id: i64, after: bool) {
        let mut filters = ClipboardFilters::favorites();
        filters.set_keyword("");
        let Ok(mut items) = self
            .db
            .load_filtered(&filters, i32::MAX as usize, "updated_at")
        else {
            return;
        };
        sort_favorites(
            &mut items,
            self.settings.favorites_sort,
            &self.settings.favorites_order,
        );
        let Some(source) = items.iter().position(|item| item.id == source_id) else {
            return;
        };
        let Some(target) = items.iter().position(|item| item.id == target_id) else {
            return;
        };
        if !crate::core::reorder::move_relative(&mut items, source, target, after) {
            return;
        }
        self.settings.favorites_order = items
            .iter()
            .map(|item| item.content_hash.to_string())
            .collect();
        self.settings.favorites_sort = crate::core::settings::FavoritesSort::Manual;
        self.settings.save();
        self.quick_items = self.load_quick_items();
    }

    /// Update the popup query independently of the main search box.
    pub fn set_quick_keyword(&mut self, keyword: &str) {
        if self.quick_keyword == keyword {
            return;
        }
        self.quick_keyword = keyword.to_string();
        self.quick_items = self.load_quick_items();
    }

    /// Toggle a content-type filter from the quick popup.

    /// The filter state the quick popup's own toggles write to.

    /// Drop a content-type filter in both windows.
    ///
    /// The type bar configuration is shared, so hiding a type must not leave
    /// either window filtering by a chip that is no longer reachable.
    pub fn deactivate_type_filter(&mut self, type_name: &str) {
        if self.filters.is_type_active(Some(type_name)) {
            self.filters.remove_type(type_name);
        }
        self.selected_ids.clear();
        self.reload_items();
    }

    /// Number of non-transfer history rows affected by the data-page
    /// "clear data" action. The cached value is refreshed alongside other
    /// titlebar/filter availability metadata, never queried from render().
    pub fn clearable_history_count(&self) -> u32 {
        self.clearable_history_count
    }

    pub fn clear_data_include_favorites(&self) -> bool {
        self.clear_data_include_favorites
    }

    pub fn clear_data_include_noted(&self) -> bool {
        self.clear_data_include_noted
    }

    /// Rows the "clear data" dialog reports for the current selection.
    pub fn clear_data_deletable_count(&self) -> u32 {
        self.clear_data_deletable_count
    }

    /// Reset the "clear data" selection to its defaults (favorites
    /// items, and noted items all retained) and refresh the reported count.
    pub fn reset_clear_data_selection(&mut self) {
        self.set_clear_data_selection(false, false);
    }

    /// Store the "clear data" selection and refresh the count it reports.
    ///
    /// Kept out of `refresh_titlebar_filter_availability` on purpose: that runs
    /// on every `reload_items()`, and counting the selection scans
    /// `clipboard_items` with a per-row tag lookup.
    pub fn set_clear_data_selection(&mut self, include_favorites: bool, include_noted: bool) {
        self.clear_data_include_favorites = include_favorites;
        self.clear_data_include_noted = include_noted;
        self.refresh_clear_data_deletable_count();
    }

    fn refresh_clear_data_deletable_count(&mut self) {
        match self.db.count_clearable_history(
            self.clear_data_include_favorites,
            self.clear_data_include_noted,
        ) {
            Ok(count) => self.clear_data_deletable_count = count,
            Err(error) => log::error!("Failed to count clearable history: {error}"),
        }
    }

    fn load_keyword_filtered_items(
        &self,
        filters: &ClipboardFilters,
    ) -> rusqlite::Result<Vec<ClipboardItem>> {
        let keywords = filters.keyword_terms();
        if keywords.is_empty() {
            return self
                .db
                .load_filtered(filters, self.query_limit(), self.order_by());
        }
        // Normalize once per search: the per-row matcher then reuses these
        // terms for every candidate instead of re-trimming and re-lowercasing
        // (and, before, re-encoding the pinyin of every field) per term.
        let terms = crate::core::search::normalize_terms(&keywords);
        if terms.len() != keywords.len() {
            // An all-whitespace term matches nothing, so the AND never holds.
            return Ok(Vec::new());
        }

        let result_limit = self.history_paging.limit.min(self.query_limit());
        let scan_limit = self.query_limit()
            .saturating_mul(KEYWORD_SEARCH_SCAN_MULTIPLIER)
            .clamp(KEYWORD_SEARCH_MIN_SCAN_LIMIT, KEYWORD_SEARCH_MAX_SCAN_LIMIT);

        // Favorites-first only reorders keyword searches. With the favorites-only
        // filter every result is already a favorite, so the single-bucket path
        // below stays active and unchanged.
        let prioritize = self.settings.search_favorites_first && !filters.is_favorites_active();

        if !prioritize {
            // Single-bucket path (existing behavior): stop as soon as the result
            // limit is reached, so disabled mode has no performance regression.
            let mut matches = Vec::new();
            let mut offset = 0;

            while offset < scan_limit && matches.len() < result_limit {
                let page_limit = KEYWORD_SEARCH_PAGE_SIZE.min(scan_limit - offset);
                let page = self.load_keyword_page(filters, &terms, page_limit, offset)?;
                if page.exhausted {
                    break;
                }
                matches.extend(page.matches.into_iter().take(result_limit - matches.len()));
                if page_limit < KEYWORD_SEARCH_PAGE_SIZE {
                    break;
                }
                offset += page_limit;
            }

            return Ok(matches);
        }

        // Favorites-first path: keep scanning until the favorite bucket is full,
        // so older favorite matches are still discovered after the regular bucket
        // reaches its limit. Both buckets preserve the database time order.
        let mut favorite_matches = Vec::new();
        let mut regular_matches = Vec::new();
        let mut offset = 0;

        'pages: while offset < scan_limit && favorite_matches.len() < result_limit {
            let page_limit = KEYWORD_SEARCH_PAGE_SIZE.min(scan_limit - offset);
            let page = self.load_keyword_page(filters, &terms, page_limit, offset)?;
            if page.exhausted {
                break;
            }

            for item in page.matches {
                if item.is_favorite {
                    if favorite_matches.len() < result_limit {
                        favorite_matches.push(item);
                    }
                } else if regular_matches.len() < result_limit {
                    regular_matches.push(item);
                }

                // Later candidates are older, so once favorites fill the result
                // limit no later item can enter the final list.
                if favorite_matches.len() >= result_limit {
                    break 'pages;
                }
            }

            if page_limit < KEYWORD_SEARCH_PAGE_SIZE {
                break;
            }
            offset += page_limit;
        }

        favorite_matches.extend(regular_matches);
        favorite_matches.truncate(result_limit);
        Ok(favorite_matches)
    }

    /// Load one page of keyword candidates with the shared pagination, foreign
    /// path filtering, in-memory keyword matching and list preview shrinking
    /// rules. Both the single-bucket and the favorites-first search paths reuse
    /// this so their candidate semantics stay in lockstep.
    ///
    /// `terms` are already normalized (see [`crate::core::search::normalize_terms`]),
    /// so every candidate row is matched without re-normalizing them.
    ///
    /// `KeywordPage::exhausted` reflects the raw database page, so an
    /// all-non-matching page advances the scan instead of being mistaken for
    /// the end of data.
    fn load_keyword_page(
        &self,
        filters: &ClipboardFilters,
        terms: &[String],
        page_limit: usize,
        offset: usize,
    ) -> rusqlite::Result<KeywordPage> {
        let mut page = self
            .db
            .load_filtered_page(filters, page_limit, offset, self.order_by())?;
        let exhausted = page.is_empty();
        page.retain(|item| self.history_item_allowed(item));
        page.retain(|item| item_matches_normalized_terms(item, terms));
        for item in &mut page {
            shrink_item_for_list(item);
        }
        Ok(KeywordPage {
            exhausted,
            matches: page,
        })
    }

    /// Hidden panels do not retain history rows or source-app display data.
    pub fn set_main_window_visible(&mut self, visible: bool) {
        self.main_window_visible = visible;
        if !visible {
            self.reset_history_paging();
            self.items = Vec::new();
            if !self.quick_window_visible {
                self.source_app_names = Vec::new();
                self.source_app_icons = Default::default();
            }
        }
    }

    /// Drop both panel lists; opening either panel rebuilds its own results.
    pub fn clear_items(&mut self) {
        self.items.clear();
        self.items.shrink_to_fit();
        self.quick_items.clear();
        self.quick_items.shrink_to_fit();
        self.selected_ids.clear();
    }

    /// Record whether the quick popup is on screen.
    ///
    /// The popup rebuilds its own page when it opens, so while it is hidden a
    /// stale page is harmless and `reload_items()` can skip that second query.
    pub fn set_quick_window_visible(&mut self, visible: bool) {
        self.quick_window_visible = visible;
        if !visible {
            self.quick_keyword.clear();
        }
    }

    /// Drop the active keyword without reloading; the caller reloads next.
    ///
    /// The show path uses this when `clear_search_on_show` is enabled: the
    /// search box is emptied on the first frame anyway, so paying for the
    /// keyword scan in `show_and_focus()` first would be wasted work.
    pub fn clear_keyword_filters(&mut self) {
        self.filters.set_keyword("");
        self.selected_ids.clear();
    }

    /// Update keyword filter and reload visible items.
    pub fn set_keyword(&mut self, keyword: &str) {
        self.filters.set_keyword(keyword);
        self.selected_ids.clear();
        if self.transfer_filter_active {
            // The transfer view filters the in-memory manifest inside
            // `visible_items()`; never touch the DB per keystroke here.
            return;
        }
        let started = Instant::now();
        self.reload_items();
        let elapsed = started.elapsed();
        // This runs on the UI thread for every keystroke. A slow filter shows up
        // as a frozen panel (issue #127), so leave a trail with enough context
        // that a user's next report can be diagnosed from `clippi.log` alone.
        if elapsed >= KEYWORD_SEARCH_SLOW_LOG {
            log::warn!(
                "search: keyword {} ascii={} filtered in {elapsed:?} ({} items)",
                keyword.chars().count(),
                keyword.is_ascii(),
                self.items.len()
            );
        }
    }

    /// Select a single content type, or show all types.
    pub fn select_type_filter(&mut self, type_name: Option<&str>) {
        if self.filters.is_type_active(type_name) {
            return;
        }
        self.filters.select_type(type_name);
        self.selected_ids.clear();
        self.reload_items();
    }

    pub fn set_source_app_filter(&mut self, name: Option<&str>) {
        self.filters.set_source_app(name);
        self.selected_ids.clear();
        self.reload_items();
    }

    /// Reset only the source dimension before the main window reloads its items.
    pub fn reset_source_filter_for_show(&mut self) -> bool {
        if !self.settings.reset_source_filter_on_show {
            return false;
        }
        self.filters.clear_source_apps();
        self.selected_ids.clear();
        true
    }

    pub fn toggle_show_source_app(&mut self) {
        self.settings.show_source_app = !self.settings.show_source_app;
        if !self.settings.show_source_app {
            self.settings.source_app_filter_enabled = false;
            self.filters.clear_source_apps();

            self.selected_ids.clear();
        }
        self.settings.save();
        self.reload_items();
    }

    pub fn toggle_source_app_filter_enabled(&mut self) {
        self.settings.source_app_filter_enabled = !self.settings.source_app_filter_enabled;
        self.filters.clear_source_apps();

        self.selected_ids.clear();
        self.settings.save();
        self.reload_items();
    }

    /// Toggle hotkeys-only filter and reload visible items.
    pub fn toggle_hotkeys_filter(&mut self) {
        self.filters.toggle_hotkeys_only();
        self.selected_ids.clear();
        self.reload_items();
    }

    pub fn reorder_type_filter(&mut self, source_key: &str, target_key: &str, after: bool) {
        let entries = &mut self.settings.type_filter_config;
        let source = entries.iter().position(|entry| entry.key == source_key);
        let target = entries.iter().position(|entry| entry.key == target_key);
        if let (Some(source), Some(target)) = (source, target) {
            if crate::core::reorder::move_relative(entries, source, target, after) {
                self.settings.save();
            }
        }
    }

    /// Select a single item, clearing previous selection.
    pub fn select_single(&mut self, id: i64) {
        self.selected_ids.clear();
        self.selected_ids.push(id);
    }

    /// Replace selection with a range of IDs (for Ctrl+click toggle and Shift+click range).
    pub fn range_select(&mut self, ids: &[i64]) {
        self.selected_ids = ids.to_vec();
    }

    /// Clear all selections.
    pub fn clear_selection(&mut self) {
        self.selected_ids.clear();
    }

    pub fn start_edit_item(&mut self, id: i64) -> bool {
        match self.db.get_by_id(id) {
            Ok(Some(item)) => {
                self.editing_item_id = id;
                self.editing_item = Some(item);
                self.editing_is_new = false;
                self.edit_session = self.edit_session.wrapping_add(1);
                true
            }
            Ok(None) => {
                log::warn!("start_edit_item({id}): item not found");
                false
            }
            Err(e) => {
                log::error!("start_edit_item({id}): {e}");
                false
            }
        }
    }

    /// Open the editor on an empty entry that has no database row yet. The row
    /// is created by [`AppState::save_new_item`] when the user saves.
    pub fn start_new_item(&mut self) {
        self.editing_item_id = NEW_ITEM_ID;
        self.editing_item = Some(empty_editor_item());
        self.editing_is_new = true;
        self.edit_session = self.edit_session.wrapping_add(1);
    }

    pub fn cancel_edit_item(&mut self) {
        self.editing_item_id = -1;
        self.editing_item = None;
        self.editing_is_new = false;
    }

    /// Create a new entry from the editor. Returns the new item id, or `None`
    /// when the content is blank, the content belongs to a row the editor
    /// cannot represent, or the write failed (the caller keeps the editor open
    /// in that case).
    ///
    /// The entry is ingested the way a captured one is — Clippi is recorded as
    /// its source app, the copy sound plays, and a `link` entry gets the same
    /// favicon/title backfill — so the editor is just another way for content to
    /// enter the history. Only the type the user picked is taken as given; the
    /// capture-time content sniffing that would override it is not applied.
    pub fn save_new_item(&mut self, text: &str, editor_type: &str) -> Option<i64> {
        if text.trim().is_empty() {
            self.show_warning_toast(I18nKey::EditEmptyContent.text());
            return None;
        }

        let (content_type, meta_type, rich_data) = Self::storage_for_editor_type(editor_type, text);
        let now = chrono::Utc::now();
        // A colour dedupes on its normalized value exactly like a copied one,
        // so typing `#ff0000` refreshes the row a copied `#FF0000` created.
        let content_hash = match crate::core::color::detect_color(text) {
            Some(color) if meta_type == "color" => crate::core::color::color_content_hash(color),
            _ => Self::hash_text(text),
        };

        // A file row (including a transfer-station row) hashes its path strings
        // and an image row hashes its path, so a hand-typed string lands on the
        // same hash as that payload without being the same content. Refreshing
        // such a row would rewrite it as text and drop its `file_data` /
        // `image_path`, so the collision is reported instead.
        let existing = match self.db.get_by_hash(content_hash) {
            Ok(existing) => existing,
            Err(e) => {
                log::error!("save_new_item: get_by_hash failed: {e}");
                None
            }
        };
        if let Some(existing) = &existing {
            let refreshable = matches!(
                existing.content_type,
                ContentType::PlainText | ContentType::RichText
            ) && existing.image_path.is_empty()
                && existing.file_data.is_empty();
            if !refreshable {
                log::info!(
                    "save_new_item: {content_hash} belongs to a {} row (id={})",
                    existing.content_type.as_str(),
                    existing.id
                );
                self.show_warning_toast(I18nKey::EditContentIsFileEntry.text());
                return None;
            }
        }

        let source = crate::platform::source::own_app_info();
        let item = ClipboardItem {
            id: 0,
            content_type: ContentType::from_str(content_type),
            full_text: text.to_string(),
            content_hash,
            created_at: now,
            updated_at: now,
            image_path: String::new(),
            image_width: 0,
            image_height: 0,
            rich_data,
            file_data: String::new(),
            is_favorite: false,
            note: String::new(),
            source_app_name: source.app_name,
            source_app_icon: source.icon_base64,
            size: text.chars().count() as i64,
            transfer_badges: Vec::new(),
            meta_type: meta_type.to_string(),
            custom_hotkey: String::new(),
            custom_hotkey_format: String::new(),
            existence_observed_at: String::new(),
        };

        // Upsert by content hash: re-creating existing content refreshes that
        // entry instead of leaving two rows with the same hash.
        if let Err(e) = self.db.upsert(&item) {
            log::error!("save_new_item: upsert failed: {e}");
            self.show_warning_toast(I18nKey::EditSaveFailed.text());
            return None;
        }
        let new_id = match self.db.get_by_hash(content_hash) {
            Ok(Some(item)) => item.id,
            other => {
                log::error!("save_new_item: get_by_hash returned {other:?}");
                return None;
            }
        };

        // The sync scope is judged against the stored row when this save
        // refreshes one: a hand-typed duplicate of a favorite is a change to a
        // favorite, which "favorites only" sync does want to publish.
        let sync_scope = existing.as_ref().unwrap_or(&item);
        let mark_sync_dirty = self.should_mark_sync_dirty(sync_scope);
        if mark_sync_dirty {
            self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
        }
        // Same feedback a capture gives: the entry reached the history.
        if self.settings.copy_sound_enabled {
            crate::services::copy_sound::play_copy_sound(&self.settings.copy_sound_file);
        }
        // A hand-written link gets the same favicon and page title a copied one
        // would. The title arrives on a worker thread and asks for a reload
        // through `needs_reload`, which the clipboard poll picks up.
        crate::services::url_assets::spawn_link_metadata(
            &item,
            &self.settings.db_path,
            self.settings.auto_fetch_url_title,
            self.needs_reload.clone(),
            self.sync_dirty.clone(),
            mark_sync_dirty,
        );
        // A hand-written entry counts toward the item limit exactly like a
        // captured one, so apply the same prune the capture path runs. A
        // refreshed row keeps its original `created_at`, so it can be the
        // oldest deletable row this very call evicts.
        let pruned = match self.db.prune_items_over_limit(self.settings.max_items) {
            Ok(pruned) => pruned,
            Err(e) => {
                log::error!("save_new_item: prune failed: {e}");
                Vec::new()
            }
        };
        self.cancel_edit_item();
        self.reload_items();
        if pruned.contains(&new_id) {
            log::info!("save_new_item: id={new_id} was pruned by the item limit");
            return Some(new_id);
        }
        self.select_single(new_id);
        log::info!(
            "save_new_item: created id={new_id} ({editor_type}, {} chars)",
            item.size
        );
        Some(new_id)
    }

    pub fn save_edited_item(&mut self, id: i64, text: &str, editor_type: &str) -> bool {
        if !self.apply_content_edit(id, text, editor_type) {
            return false;
        }
        self.cancel_edit_item();
        true
    }

    /// Write edited content into an existing entry.
    ///
    /// The editor panel's save and the external editor's read-back both land
    /// here. Ending the edit session is the caller's business: an external save
    /// must not close a panel the user has open on another entry.
    fn apply_content_edit(&mut self, id: i64, text: &str, editor_type: &str) -> bool {
        // Pre-flight: is the item in sync scope? Check before DB write.
        // The edited entry can be outside the currently loaded/filtered page.
        let existing = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => return false,
            Err(e) => {
                log::error!("apply_content_edit({id}): cannot read item: {e}");
                return false;
            }
        };
        let mark_dirty = self.should_mark_sync_dirty(&existing);
        let (content_type, meta_type, rebuilt_rich_data) =
            Self::storage_for_editor_type(editor_type, text);
        // Saving an RTF entry whose text was not touched keeps the stored
        // payload, and with it the original formatting: a plain-text edit
        // cannot reproduce it, so only an edited text is rebuilt.
        let keeps_stored_payload = editor_type == "rtf"
            && text == existing.full_text
            && RichData::from_json(&existing.rich_data).rtf.is_some();
        let rich_data = if keeps_stored_payload {
            existing.rich_data
        } else {
            rebuilt_rich_data
        };
        match self
            .db
            .update_content_with_rich_data(id, text, content_type, meta_type, &rich_data)
        {
            Ok(true) => {
                if mark_dirty {
                    self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
                }
                // Incremental update: preserve scroll position (consistent with
                // update_note / toggle_favorite). The item keeps its current
                // position; re-sort happens on next window open via reload_items().
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.full_text = text.to_string();
                    item.content_type = ContentType::from_str(content_type);
                    item.meta_type = meta_type.to_string();
                    item.rich_data = rich_data;
                    item.image_path.clear();
                    item.file_data.clear();
                    item.image_width = 0;
                    item.image_height = 0;
                    item.size = text.chars().count() as i64;
                    item.updated_at = chrono::Utc::now();
                    let mut hasher = std::collections::hash_map::DefaultHasher::new();
                    std::hash::Hash::hash(&text, &mut hasher);
                    item.content_hash = std::hash::Hasher::finish(&hasher);
                }
                if self.quick_window_visible {
                    self.reload_quick_items();
                }
                true
            }
            Ok(false) => false,
            Err(e) => {
                log::error!("apply_content_edit({id}): {e}");
                false
            }
        }
    }

    /// Dedupe hash of raw text, matching `ClipboardItem::new_text` and therefore
    /// the clipboard capture path.
    fn hash_text(text: &str) -> u64 {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&text, &mut hasher);
        std::hash::Hasher::finish(&hasher)
    }

    fn storage_for_editor_type(
        editor_type: &str,
        text: &str,
    ) -> (&'static str, &'static str, String) {
        match editor_type {
            "markdown" => ("rich_text", "markdown", String::new()),
            "html" => {
                let rich = RichData {
                    html: Some(text.to_string()),
                    ..Default::default()
                };
                ("rich_text", "html", rich.to_json())
            }
            // RTF entries are edited as visible text, so the payload is rebuilt
            // from it (the original formatting cannot survive a text edit).
            // `apply_content_edit` keeps the stored payload when the text is
            // unchanged, so an unmodified save does not lose its formatting.
            "rtf" => {
                let rich = RichData {
                    rtf: Some(crate::core::rtf_text::plain_text_to_rtf(text)),
                    ..Default::default()
                };
                ("rich_text", "rtf", rich.to_json())
            }
            "link" => ("plain_text", "link", String::new()),
            "path" => ("plain_text", "path", String::new()),
            "color" => ("plain_text", "color", String::new()),
            "email" => ("plain_text", "email", String::new()),
            "phone" => ("plain_text", "phone", String::new()),
            "secret" => ("plain_text", "secret", String::new()),
            _ => ("plain_text", "", String::new()),
        }
    }

    pub fn clear_toast(&mut self) {
        self.toast_message = None;
        self.toast_is_warning = false;
    }

    pub fn show_toast(&mut self, message: impl Into<String>) {
        self.toast_message = Some(message.into());
        self.toast_is_warning = false;
    }

    pub fn show_warning_toast(&mut self, message: impl Into<String>) {
        self.toast_message = Some(message.into());
        self.toast_is_warning = true;
    }

    pub fn take_bitmap_paste_finished(&self) -> bool {
        self.bitmap_paste_finished.swap(false, Ordering::SeqCst)
    }

    /// Touch the usage time of one or more items: one database transaction
    /// for the whole set, then a single in-memory reorder. Callers pass the
    /// full items already read for the copy/paste operation (no re-read by
    /// ID); the in-memory update never inserts items that are not part of
    /// the current filter result.
    fn touch_items_usage(&mut self, items: &[ClipboardItem]) {
        if items.is_empty() {
            return;
        }
        let mark_dirty = items.iter().any(|item| self.should_mark_sync_dirty(item));
        let now = chrono::Utc::now().to_rfc3339();
        let ids = dedupe_ids(&items.iter().map(|item| item.id).collect::<Vec<_>>());
        if let Some(path) = self.db.file_path().filter(|path| !path.is_empty()) {
            let identities = ids
                .iter()
                .filter_map(|id| {
                    items
                        .iter()
                        .find(|item| item.id == *id)
                        .map(|item| (*id, item.content_hash as i64))
                })
                .collect();
            if crate::services::usage_touch::enqueue(
                path.to_owned(),
                identities,
                now.clone(),
                mark_dirty,
                self.sync_dirty.clone(),
                self.needs_reload.clone(),
            ) {
                self.record_usage_in_memory(&ids, &now);
            } else {
                log::error!("background usage update worker is unavailable");
            }
            return;
        }
        let touch_result = self.db.touch_items(&ids, &now);
        match touch_result {
            Ok(_) => {
                if mark_dirty {
                    self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
                }
                self.record_usage_in_memory(&ids, &now);
            }
            Err(e) => log::error!("touch_items_usage: {e}"),
        }
    }

    fn record_usage_in_memory(&mut self, ids: &[i64], now: &str) {
        self.apply_usage_touch_in_memory(ids, now);
        for &id in ids {
            if !self.last_usage_touched_ids.contains(&id) {
                self.last_usage_touched_ids.push(id);
            }
        }
    }

    fn touch_item_usage(&mut self, item: &ClipboardItem) {
        self.touch_items_usage(std::slice::from_ref(item));
    }

    /// In-memory half of a usage-time update: refresh `updated_at` for the
    /// touched ids that are currently visible and reorder once. Items outside
    /// the current filter result are only updated in the database.
    fn apply_usage_touch_in_memory(&mut self, ids: &[i64], now: &str) {
        let ts = chrono::DateTime::parse_from_rfc3339(now)
            .map(|dt| dt.with_timezone(&chrono::Utc))
            .unwrap_or_else(|_| chrono::Utc::now());
        let mut hit = false;
        for id in ids {
            if let Some(item) = self.items.iter_mut().find(|item| item.id == *id) {
                item.updated_at = ts;
                hit = true;
            }
        }
        if hit {
            let favorites_first = self.settings.search_favorites_first
                && self.filters.has_keyword()
                && !self.filters.is_favorites_active();
            reorder_by_usage(
                &mut self.items,
                self.settings.sort_by_created,
                favorites_first,
            );
        }
    }

    /// Consume the pending list-sync request. A full reload supersedes the
    /// accumulated IDs when the action also changed item content.
    pub(crate) fn take_usage_sync_request(&mut self) -> (Vec<i64>, bool) {
        (
            std::mem::take(&mut self.last_usage_touched_ids),
            std::mem::take(&mut self.usage_sync_requires_full_reload),
        )
    }

    /// A full list sync already includes every pending usage update.
    pub(crate) fn clear_usage_sync_request(&mut self) {
        self.last_usage_touched_ids.clear();
        self.usage_sync_requires_full_reload = false;
    }

    fn order_by(&self) -> &'static str {
        if self.settings.sort_by_created {
            "created_at"
        } else {
            "updated_at"
        }
    }

    fn query_limit(&self) -> usize {
        if self.settings.max_items == 0 {
            200
        } else {
            (self.settings.max_items as usize)
                .saturating_mul(2)
                .max(200)
        }
    }

    pub fn open_original_image(&self, id: i64) {
        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("open_original_image: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("open_original_image: db error for {id}: {e}");
                return;
            }
        };
        if !item.image_path.is_empty() {
            let path = item.image_path.clone();
            // --- Spawn on a background thread — ShellExecuteW can pump Windows ---
            // messages internally (DDE/COM) and deadlock if called from the
            // --- GPUI main thread event handler. ---
            std::thread::spawn(move || {
                open_system_target(&path);
            });
        }
    }

    /// Paste the image file path as plain text.
    pub fn paste_image_path(&mut self, id: i64) {
        use crate::platform::paste::{paste_after_delay, restore_paste_target};

        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("paste_image_path: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("paste_image_path: db error for {id}: {e}");
                return;
            }
        };
        if item.image_path.is_empty() {
            return;
        }
        self.touch_item_usage(&item);
        self.write_text_to_clipboard_internal(&item.image_path);
        restore_paste_target();
        let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
        paste_after_delay(shortcuts);
    }

    /// Paste the file paths as plain text.
    pub fn paste_file_path(&mut self, id: i64) {
        use crate::platform::paste::{paste_after_delay, restore_paste_target};

        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("paste_file_path: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("paste_file_path: db error for {id}: {e}");
                return;
            }
        };
        if item.file_data.is_empty() {
            return;
        }
        let file_data = FileData::from_json(&item.file_data);
        if file_data.files.is_empty() {
            return;
        }
        let paths_text: String = file_data
            .files
            .iter()
            .map(|f| f.path.clone())
            .collect::<Vec<_>>()
            .join("\n");

        self.touch_item_usage(&item);
        self.write_text_to_clipboard_internal(&paths_text);
        restore_paste_target();
        let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
        paste_after_delay(shortcuts);
    }

    pub fn open_favorite_target(&self, id: i64) {
        let Ok(Some(item)) = self.db.get_by_id(id) else {
            return;
        };
        let targets = if item.meta_type == "link" {
            let value = item.full_text.trim();
            vec![
                if value.starts_with("https://") || value.starts_with("http://") {
                    value.to_string()
                } else {
                    format!("https://{value}")
                },
            ]
        } else if item.content_type == ContentType::File {
            FileData::from_json(&item.file_data)
                .files
                .into_iter()
                .map(|file| file.path)
                .collect()
        } else if item.meta_type == "path" {
            vec![item.full_text.clone()]
        } else {
            return;
        };
        let link = item.meta_type == "link";
        std::thread::spawn(move || {
            for target in targets {
                if link || std::path::Path::new(&target).exists() {
                    open_system_target(&target);
                }
            }
        });
    }

    pub fn open_item_location(&self, id: i64) {
        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("open_item_location: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("open_item_location: db error for {id}: {e}");
                return;
            }
        };

        // ── Link: open in browser ─────────────────────────────────
        if item.meta_type == "link" {
            if item.full_text.is_empty() {
                log::warn!("open_item_location: link item {id} has empty full_text");
                return;
            }
            let mut text = item.full_text.clone();
            // Protocol-less URLs need a scheme for ShellExecuteW to
            // dispatch them to the browser instead of treating them as
            // file-system paths.
            if !text.starts_with("http://") && !text.starts_with("https://") {
                text = format!("https://{}", text);
            }
            let target = text;

            // ── Lazy URL metadata backfill for old/synced link items ─────
            let mark_sync_dirty = self.should_mark_sync_dirty(&item);
            crate::services::url_assets::spawn_link_open_backfill(
                item.full_text.clone(),
                item.content_hash,
                self.settings.db_path.clone(),
                item.rich_data.clone(),
                self.settings.auto_fetch_url_title,
                self.sync_dirty.clone(),
                mark_sync_dirty,
            );

            // --- Spawn on a background thread to avoid ShellExecuteW ---
            // --- deadlock on the GPUI main thread (DDE/COM message pumping). ---
            std::thread::spawn(move || {
                open_system_target(&target);
            });
            return;
        }

        // ── Path: reveal in Explorer (not open/execute) ──────────
        if item.meta_type == "path" {
            if item.full_text.is_empty() {
                log::warn!("open_item_location: path item {id} has empty full_text");
                return;
            }

            // ── Lazy drive-label fill for old path items ──────────
            let rd = RichData::from_json(&item.rich_data);
            if rd.drive_label.is_none() {
                if let Some(label) = crate::core::types::path_drive_label(&item.full_text) {
                    let resolved = crate::core::paths::resolve_db_path(&self.settings.db_path);
                    if let Ok(db) = crate::core::db::Database::open(&resolved.to_string_lossy()) {
                        let mut new_rd = rd;
                        new_rd.drive_label = Some(label);
                        let _ = db.update_rich_data(item.id, &new_rd.to_json());
                    }
                }
            }

            // Reveal in Explorer if the path exists locally;
            // silently skip non-existent paths.
            if crate::core::types::path_exists(&item.full_text) {
                let path = item.full_text.clone();
                std::thread::spawn(move || {
                    reveal_file_location(&path);
                });
            }
            return;
        }

        // ── File list: reveal first file in Explorer ─────────────────
        if item.content_type == ContentType::File {
            let file_data = FileData::from_json(&item.file_data);
            if let Some(first) = file_data.files.first() {
                let path = first.path.clone();
                // --- Spawn on a background thread to avoid ShellExecuteW ---
                // --- deadlock on the GPUI main thread (DDE/COM message pumping). ---
                std::thread::spawn(move || {
                    reveal_file_location(&path);
                });
            }
            return;
        }

        log::warn!(
            "open_item_location: item {id} has no openable location \
             (content_type={:?}, meta_type={:?})",
            item.content_type,
            item.meta_type,
        );
    }

    /// Open a text entry in the system's default text editor.
    ///
    /// The text is written to a file under the temp directory and handed to the
    /// shell, which launches whatever application owns `.txt`.
    ///
    /// The mirror file stays watched: whatever the external editor saves is
    /// read back into the entry by [`Self::poll_external_editor_edits`].
    pub fn open_item_in_editor(&mut self, id: i64) {
        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("open_item_in_editor: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("open_item_in_editor: db error for {id}: {e}");
                return;
            }
        };
        if item.meta_type == "secret" {
            return;
        }
        let text = editor_text(&item);
        if text.trim().is_empty() {
            log::warn!("open_item_in_editor: item {id} has no text");
            return;
        }

        let Some(path) = self.mirror_for_external_editor(&item, &text) else {
            self.show_toast(I18nKey::ToastOpenExternalFailed.text());
            return;
        };

        // --- Spawn on a background thread — ShellExecuteW can pump Windows ---
        // --- messages internally (DDE/COM) and deadlock if called from the ---
        // --- GPUI main thread event handler.                               ---
        std::thread::spawn(move || {
            open_system_target(&path.to_string_lossy());
        });
    }

    /// Write the entry's text to its mirror file and start watching it.
    ///
    /// Returns the file path, or `None` when the write failed. The file is
    /// named by item ID and content hash, so re-opening an unchanged entry
    /// reuses one file without sharing it with another entry of the same text.
    fn mirror_for_external_editor(
        &mut self,
        item: &ClipboardItem,
        text: &str,
    ) -> Option<std::path::PathBuf> {
        let directory = crate::core::paths::editor_mirror_dir();
        if let Err(e) = std::fs::create_dir_all(&directory) {
            log::error!(
                "open_item_in_editor: cannot create {}: {e}",
                directory.display()
            );
            return None;
        }
        let path = directory.join(format!(
            "{}-{:016x}.{}",
            item.id,
            item.content_hash,
            editor_file_extension(item.editor_type())
        ));
        if let Err(e) = std::fs::write(&path, text.as_bytes()) {
            log::error!("open_item_in_editor: cannot write {}: {e}", path.display());
            return None;
        }

        #[cfg(target_os = "windows")]
        crate::services::poll_loop::watch_editor_directory(&directory);
        crate::services::poll_loop::wake();
        let (seen_len, seen_modified) = file_stamp(&path).unwrap_or((0, None));
        self.external_editor_targets
            .retain(|target| target.item_id != item.id);
        self.external_editor_targets.push(ExternalEditorTarget {
            item_id: item.id,
            path: path.clone(),
            written_hash: Self::hash_text(text),
            item_hash: item.content_hash,
            seen_len,
            seen_modified,
        });
        // The oldest mirror stops being watched once the list is full.
        if self.external_editor_targets.len() > EXTERNAL_EDITOR_MAX_TARGETS {
            self.external_editor_targets.remove(0);
        }
        Some(path)
    }

    /// Read mirrored files back into their entries.
    ///
    /// Called from the WindowManager poll loop: one stat per mirrored file per
    /// tick, and a read only when the file's length or mtime moved. Returns
    /// true when an entry changed, so the caller can refresh the list.
    #[cfg(not(target_os = "windows"))]
    pub fn has_external_editor_targets(&self) -> bool {
        !self.external_editor_targets.is_empty()
    }

    pub fn poll_external_editor_edits(&mut self) -> bool {
        if self.external_editor_targets.is_empty() {
            return false;
        }

        let mut updated = false;
        let mut watching = Vec::with_capacity(self.external_editor_targets.len());
        for mut target in std::mem::take(&mut self.external_editor_targets) {
            let Some((len, modified)) = file_stamp(&target.path) else {
                // Atomic-save editors briefly move the old file away before
                // renaming the replacement into place. Keep watching.
                watching.push(target);
                continue;
            };
            if len == target.seen_len && modified == target.seen_modified {
                watching.push(target);
                continue;
            }
            if len > EXTERNAL_EDITOR_MAX_BYTES {
                log::warn!(
                    "external editor mirror {} is too large to read back",
                    target.path.display()
                );
                continue;
            }
            let text = match std::fs::read_to_string(&target.path) {
                Ok(text) => text,
                Err(e) => {
                    // A half-written file, or an encoding we cannot read. Keep
                    // watching — the next save may land cleanly.
                    log::warn!(
                        "external editor mirror {} could not be read: {e}",
                        target.path.display()
                    );
                    watching.push(target);
                    continue;
                }
            };
            let hash = Self::hash_text(&text);
            if hash == target.written_hash {
                target.seen_len = len;
                target.seen_modified = modified;
                watching.push(target);
                continue;
            }

            // The entry keeps its own type: an external save is the same edit
            // the editor panel would make with its type left alone.
            let item_id = target.item_id;
            let current = match self.db.get_by_id(item_id) {
                Ok(Some(item)) => item,
                Ok(None) => {
                    log::warn!("external editor mirror for deleted item {item_id} dropped");
                    continue;
                }
                Err(e) => {
                    log::warn!(
                        "external editor mirror for item {item_id} could not be checked: {e}"
                    );
                    watching.push(target);
                    continue;
                }
            };
            if current.content_hash != target.item_hash {
                // An in-app edit happened after this mirror was opened. The
                // external copy is now stale; never overwrite the newer entry.
                log::warn!("external editor mirror for item {item_id} conflicts with a newer edit");
                self.show_toast(I18nKey::ToastExternalEditConflict.text());
                continue;
            }
            let editor_type = current.editor_type();
            if editor_type == "secret" {
                continue;
            }

            if self.apply_content_edit(item_id, &text, editor_type) {
                log::info!("external edit synced back into item {item_id}");
                self.show_toast(I18nKey::ToastExternalEditSynced.text());
                target.written_hash = hash;
                target.item_hash = hash;
                target.seen_len = len;
                target.seen_modified = modified;
                updated = true;
            }
            watching.push(target);
        }
        self.external_editor_targets = watching;
        updated
    }

    pub fn qr_action(&mut self, id: i64) {
        let qr_text = match self.db.get_by_id(id) {
            Ok(Some(item)) => RichData::from_json(&item.rich_data).qr_text,
            Ok(None) => {
                log::warn!("qr_action: item {id} not found");
                None
            }
            Err(e) => {
                log::error!("qr_action: db error for {id}: {e}");
                None
            }
        };

        if let Some(text) = qr_text {
            self.handle_qr_text(text);
        } else {
            self.show_toast(I18nKey::ToastNoQr.text());
        }
    }

    pub fn qr_detect(&mut self, id: i64) {
        let qr_text = match self.db.get_by_id(id) {
            Ok(Some(item)) => {
                let rich = RichData::from_json(&item.rich_data);
                if rich.qr_text.is_some() {
                    rich.qr_text
                } else if !item.image_path.is_empty() {
                    match crate::core::qr::detect_qr(std::path::Path::new(&item.image_path)) {
                        Ok(Some(text)) => {
                            let mut next_rich = RichData::from_json(&item.rich_data);
                            next_rich.qr_text = Some(text.clone());
                            if let Err(e) = self.db.update_rich_data(id, &next_rich.to_json()) {
                                log::error!("qr_detect: update rich_data failed for {id}: {e}");
                            }
                            self.reload_items();
                            Some(text)
                        }
                        Ok(None) => None,
                        Err(e) => {
                            log::error!("qr_detect: {e}");
                            None
                        }
                    }
                } else {
                    None
                }
            }
            Ok(None) => {
                log::warn!("qr_detect: item {id} not found");
                None
            }
            Err(e) => {
                log::error!("qr_detect: db error for {id}: {e}");
                None
            }
        };

        if let Some(text) = qr_text {
            self.handle_qr_text(text);
        } else {
            self.show_toast(I18nKey::ToastNoQr.text());
        }
    }

    pub fn paste_ocr(&mut self, id: i64) {
        // Keep the full item for the usage-time update below; the OCR load
        // tuple only carries what the recognition path needs.
        let (ocr_load, item) = match self.db.get_by_id(id) {
            Ok(Some(item)) => {
                let rich = RichData::from_json(&item.rich_data);
                let load = match rich.ocr_text.filter(|text| !text.trim().is_empty()) {
                    Some(cached) => Some((cached, true, String::new(), String::new())),
                    None if item.image_path.is_empty() => None,
                    None => Some((
                        String::new(),
                        false,
                        item.image_path.clone(),
                        item.rich_data.clone(),
                    )),
                };
                (load, Some(item))
            }
            Ok(None) => {
                log::warn!("paste_ocr: item {id} not found");
                (None, None)
            }
            Err(e) => {
                log::error!("paste_ocr: db error for {id}: {e}");
                (None, None)
            }
        };

        let ocr_text = match ocr_load {
            Some((cached, true, _, _)) => Some(cached),
            Some((_, false, img_path, existing_rich)) => {
                let engine = crate::core::ocr::create_ocr_engine();
                match engine.recognize(std::path::Path::new(&img_path)) {
                    Ok(text) if !text.trim().is_empty() => {
                        let mut next_rich = RichData::from_json(&existing_rich);
                        next_rich.ocr_text = Some(text.clone());
                        match self.db.update_rich_data(id, &next_rich.to_json()) {
                            Ok(_) => {
                                // OCR changes the card payload and potentially
                                // its measured height. Do not reuse the stale
                                // incremental list cache after this action.
                                self.usage_sync_requires_full_reload = true;
                            }
                            Err(e) => {
                                log::error!("paste_ocr: update rich_data failed for {id}: {e}");
                            }
                        }
                        self.reload_items();
                        Some(text)
                    }
                    Ok(_) => None,
                    Err(e) => {
                        log::error!("OCR error for item {id}: {e}");
                        None
                    }
                }
            }
            _ => None,
        };

        if let Some(text) = ocr_text {
            // --- Use skip_next (not batch_pasting) — the OCR text written to ---
            // --- clipboard is internal and should be "consumed" by the listener ---
            // (skip one cycle + update baseline seq#) rather than recorded
            // as a new history entry. This matches the Slint-era behaviour.
            if let Some(item) = item.as_ref() {
                self.touch_item_usage(item);
            }
            self.write_text_to_clipboard_internal(&text);
            crate::platform::paste::restore_paste_target();
            let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
            crate::platform::paste::paste_after_delay(shortcuts);
        } else {
            self.show_toast(I18nKey::ToastNoOcr.text());
        }
    }

    pub fn extract_item_links(&mut self, id: i64) {
        let Ok(Some(item)) = self.db.get_by_id(id) else {
            return;
        };
        if !matches!(
            item.content_type,
            ContentType::PlainText | ContentType::RichText
        ) {
            return;
        }
        let rich = RichData::from_json(&item.rich_data);
        let links = crate::core::links::extract_content(&item.full_text, rich.html.as_deref());
        if links.is_empty() {
            self.show_toast(I18nKey::ToastNoLinks.text());
            return;
        }
        let source = crate::core::types::SourceAppInfo {
            app_name: item.source_app_name.clone(),
            icon_base64: item.source_app_icon.clone(),
        };
        let mut all_extracted = true;
        for link in links {
            let mut entry =
                ClipboardItem::new_text(0, &link, ContentType::PlainText, Some(&source), None);
            entry.meta_type = "link".into();
            entry.size = link.chars().count() as i64;
            // Stable, source-specific identity keeps retries idempotent without
            // colliding with ordinary copied links or the original item.
            entry.content_hash = Self::hash_text(&format!(
                "extract:{}:{}:{}",
                item.id, item.content_hash, link
            ));
            match self.db.get_by_hash(entry.content_hash) {
                Ok(Some(_)) => continue, // Preserve existing titles, tags and edits.
                Ok(None) => {}
                Err(e) => {
                    all_extracted = false;
                    log::error!("extract links lookup: {e}");
                    continue;
                }
            }
            if let Err(e) = self.db.upsert(&entry) {
                all_extracted = false;
                log::error!("extract links: {e}");
                continue;
            }
            let dirty = self.should_mark_sync_dirty(&entry);
            if dirty {
                self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
            }
            crate::services::url_assets::spawn_link_metadata(
                &entry,
                &self.settings.db_path,
                self.settings.auto_fetch_url_title,
                self.needs_reload.clone(),
                self.sync_dirty.clone(),
                dirty,
            );
        }
        if all_extracted
            && self.settings.auto_detect_links
            && self.settings.delete_source_after_link_extraction
        {
            self.delete_item(id);
        }
        if self.settings.max_items > 0 {
            let _ = self
                .db
                .prune_items_over_limit_preserving(self.settings.max_items, Some(id));
        }
        self.reload_items();
    }

    fn handle_qr_text(&mut self, text: String) {
        if text.starts_with("http://") || text.starts_with("https://") {
            // --- Spawn on a background thread — open_releases_page calls ---
            // --- ShellExecuteW which can pump Windows messages internally ---
            // (DDE/COM) and deadlock if called from the GPUI main thread.
            let url = text;
            std::thread::spawn(move || {
                open_system_target(&url);
            });
            return;
        }
        if self.write_text_to_clipboard_internal(&text) {
            self.show_toast(I18nKey::ToastQrCopied.text());
        }
    }

    /// Run a clipboard write while suppressing history capture through the
    /// shared `batch_pasting` / `skip_next` one-shot flags. Used by every
    /// internal clipboard write (paste-as-*, re-copy, paste-plain hotkey) so
    /// the listener never records the write as a new history entry (AC-6).
    pub(crate) fn with_internal_clipboard_write<T>(
        batch_pasting: &Arc<AtomicBool>,
        skip_next: &Arc<AtomicBool>,
        operation: impl FnOnce() -> T,
    ) -> T {
        batch_pasting.store(true, Ordering::SeqCst);
        let result = operation();
        crate::platform::clipboard::mark_internal_clipboard_write(skip_next);
        batch_pasting.store(false, Ordering::SeqCst);
        result
    }

    pub(crate) fn write_item_to_clipboard_internal(
        &self,
        item: &ClipboardItem,
        copy_as_plain_text: bool,
    ) -> bool {
        Self::with_internal_clipboard_write(&self.batch_pasting, &self.skip_next, || {
            crate::services::clipboard_ops::write_item_to_clipboard(item, copy_as_plain_text)
        })
    }

    fn write_item_as_plain_text_to_clipboard_internal(&self, item: &ClipboardItem) {
        Self::with_internal_clipboard_write(&self.batch_pasting, &self.skip_next, || {
            crate::services::clipboard_ops::write_item_as_plain_text_to_clipboard(item);
        });
    }

    fn write_text_to_clipboard_internal(&self, text: &str) -> bool {
        Self::with_internal_clipboard_write(&self.batch_pasting, &self.skip_next, || {
            crate::services::clipboard_ops::write_text_to_clipboard(text)
        })
    }

    pub(crate) fn replace_copied_text(&self, original: &str, cleaned: &str) {
        crate::platform::clipboard::with_clipboard_context(|ctx| {
            // A newer external copy must not be replaced by a delayed capture.
            if clipboard_rs::Clipboard::get_text(ctx).is_ok_and(|text| text == original) {
                Self::with_internal_clipboard_write(&self.batch_pasting, &self.skip_next, || {
                    clipboard_rs::Clipboard::set_text(ctx, cleaned.to_string()).is_ok()
                });
            }
        });
    }

    /// Paste picker text without inserting an application-generated history entry.

    /// Copy a single item to the system clipboard (no paste simulation).
    pub fn copy_item(&mut self, id: i64, copy_as_plain_text: bool) {
        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("copy_item: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("copy_item: db error for {id}: {e}");
                return;
            }
        };
        self.touch_item_usage(&item);
        let mut item = item;
        if self.settings.remove_blank_lines {
            crate::core::text_cleanup::remove_blank_lines(&mut item);
        }
        if self.write_item_to_clipboard_internal(&item, copy_as_plain_text) {
            let mut copied = item;
            copied.created_at = chrono::Utc::now();
            self.publish_copy_preview(&copied);
        }
    }

    pub(crate) fn publish_copy_preview(&mut self, item: &crate::core::types::ClipboardItem) {
        if self.settings.copy_sound_enabled {
            crate::services::copy_sound::play_copy_sound(&self.settings.copy_sound_file);
        }
        let captured_at = item.created_at.timestamp_micros();
        if self.continuous_copy.accepts(captured_at) {
            self.continuous_copy.push(item.clone(), captured_at);
        }
        if !self.settings.file_station_ball && !self.continuous_copy.recording {
            return;
        }
        self.copied_previews.push_back(item.copy_preview(256));
        while self.copied_previews.len() > 32 {
            self.copied_previews.pop_front();
        }
    }

    /// Paste a single item: write to clipboard, restore focus, simulate Ctrl+V.
    pub fn paste_item(&mut self, id: i64, copy_as_plain_text: bool) {
        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("paste_item: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("paste_item: db error for {id}: {e}");
                return;
            }
        };

        self.paste_snapshot(item, copy_as_plain_text);
    }
    pub fn paste_next_continuous(&mut self) -> bool {
        if !self.pending_images.is_empty() {
            return false;
        }
        let Some(item) = self
            .continuous_copy
            .next(chrono::Utc::now().timestamp_micros())
            .cloned()
        else {
            return false;
        };
        if self.paste_snapshot(item, self.settings.copy_as_plain_text) {
            self.continuous_copy.advance();
            true
        } else {
            false
        }
    }
    fn paste_snapshot(&mut self, item: ClipboardItem, copy_as_plain_text: bool) -> bool {
        use crate::platform::paste::{paste_after_delay, restore_paste_target};
        let mut item = item;
        if self.settings.remove_blank_lines {
            crate::core::text_cleanup::remove_blank_lines(&mut item);
        }
        self.touch_item_usage(&item);
        let is_file = item.content_type == ContentType::File
            || (item.content_type == ContentType::Image && !item.image_path.is_empty());
        let expected = if copy_as_plain_text {
            crate::services::clipboard_ops::plain_text_for_item(&item)
        } else {
            item.full_text.clone()
        };
        if !self.write_item_to_clipboard_internal(&item, copy_as_plain_text) {
            return false;
        }

        if !expected.is_empty() && !is_file {
            let verified = crate::services::clipboard_ops::verify_clipboard_content(&expected, 200);
            if !verified {
                log::warn!("Clipboard verification timed out during paste");
                return false;
            }
        }
        if is_file {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        restore_paste_target();
        let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
        paste_after_delay(shortcuts);
        true
    }

    /// Paste an image as bitmap data for apps that do not accept file references.
    pub fn paste_image_as_bitmap(&mut self, id: i64) {
        use crate::core::types::ContentType;
        use crate::platform::paste::{paste_after_delay, restore_paste_target};

        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("paste_image_as_bitmap: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("paste_image_as_bitmap: db error for {id}: {e}");
                return;
            }
        };

        if item.content_type != ContentType::Image || item.image_path.is_empty() {
            return;
        }

        self.touch_item_usage(&item);
        self.bitmap_paste_finished.store(false, Ordering::SeqCst);
        self.show_toast(I18nKey::ToastPreparingBitmapImage.text());
        let image_path = item.image_path.clone();
        let item_id = item.id;
        let batch_pasting = self.batch_pasting.clone();
        let skip_next = self.skip_next.clone();
        let bitmap_paste_finished = self.bitmap_paste_finished.clone();
        let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());

        std::thread::spawn(move || {
            let Some(img_data) = crate::services::clipboard_ops::load_image_bitmap(&image_path)
            else {
                bitmap_paste_finished.store(true, Ordering::SeqCst);
                crate::services::poll_loop::wake();
                return;
            };

            let wrote = Self::with_internal_clipboard_write(&batch_pasting, &skip_next, || {
                crate::services::clipboard_ops::write_bitmap_image_to_clipboard(img_data)
            });

            if !wrote {
                log::warn!("paste_image_as_bitmap: failed to write image for item {item_id}");
                bitmap_paste_finished.store(true, Ordering::SeqCst);
                crate::services::poll_loop::wake();
                return;
            }

            if !crate::services::clipboard_ops::verify_clipboard_image(500) {
                log::warn!("paste_image_as_bitmap: image verification failed for item {item_id}");
                std::thread::sleep(std::time::Duration::from_millis(100));
            }

            bitmap_paste_finished.store(true, Ordering::SeqCst);
                crate::services::poll_loop::wake();
            restore_paste_target();
            paste_after_delay(shortcuts);
        });
    }

    /// Paste a single item as plain text: write plain text to clipboard, restore focus, simulate Ctrl+V.
    pub fn paste_item_plain(&mut self, id: i64) {
        use crate::platform::paste::{paste_after_delay, restore_paste_target};

        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("paste_item_plain: item {id} not found");
                return;
            }
            Err(e) => {
                log::error!("paste_item_plain: db error for {id}: {e}");
                return;
            }
        };

        self.touch_item_usage(&item);
        let is_file_or_image = item.content_type == ContentType::File
            || (item.content_type == ContentType::Image && !item.image_path.is_empty());
        let expected = crate::services::clipboard_ops::plain_text_for_item(&item);
        self.write_item_as_plain_text_to_clipboard_internal(&item);

        if !expected.is_empty() {
            let verified = crate::services::clipboard_ops::verify_clipboard_content(&expected, 200);
            if !verified {
                log::warn!("Clipboard text verification timed out while pasting item {id}");
            }
        }
        if is_file_or_image {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }

        restore_paste_target();
        let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
        paste_after_delay(shortcuts);
    }

    /// Convert a color item from HEX to RGB and paste.
    pub fn paste_as_rgb(&mut self, id: i64) {
        use crate::core::color::detect_color;
        use crate::platform::paste::{paste_after_delay, restore_paste_target};

        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            _ => {
                log::warn!("paste_as_rgb: item {id} not found");
                return;
            }
        };

        if let Some(color) = detect_color(&item.full_text) {
            self.touch_item_usage(&item);
            let rgb_text = color.to_rgb();
            self.write_text_to_clipboard_internal(&rgb_text);
            crate::services::clipboard_ops::verify_clipboard_content(&rgb_text, 200);
            restore_paste_target();
            let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
            paste_after_delay(shortcuts);
        }
    }

    /// Convert a color item from RGB to HEX and paste.
    pub fn paste_as_hex(&mut self, id: i64) {
        use crate::core::color::detect_color;
        use crate::platform::paste::{paste_after_delay, restore_paste_target};

        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            _ => {
                log::warn!("paste_as_hex: item {id} not found");
                return;
            }
        };

        if let Some(color) = detect_color(&item.full_text) {
            self.touch_item_usage(&item);
            let hex_text = color.to_css_hex();
            self.write_text_to_clipboard_internal(&hex_text);
            crate::services::clipboard_ops::verify_clipboard_content(&hex_text, 200);
            restore_paste_target();
            let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
            paste_after_delay(shortcuts);
        }
    }

    /// Batch paste multiple items sequentially.
    pub fn batch_paste(&mut self, ids: &[i64], copy_as_plain_text: bool) {
        use crate::core::types::ContentType;
        use crate::platform::paste::{paste_after_delay, paste_sync, restore_paste_target};

        // --- Suppress clipboard recording during batch paste to prevent ---
        // --- intermediate writes (newline separators) from being captured. ---
        self.batch_pasting
            .store(true, std::sync::atomic::Ordering::SeqCst);

        let items: Vec<crate::core::types::ClipboardItem> = ids
            .iter()
            .filter_map(|&id| self.db.get_by_id(id).ok().flatten())
            .map(|mut item| {
                if self.settings.remove_blank_lines {
                    crate::core::text_cleanup::remove_blank_lines(&mut item);
                }
                item
            })
            .collect();

        // Usage-time update: one transaction + one in-memory reorder for the
        // whole batch (replaces the per-item touch + full list reload).
        self.touch_items_usage(&items);

        let n = items.len();
        for (i, item) in items.iter().enumerate() {
            // --- Newline separator between items (not before first) ---
            if i > 0 {
                crate::services::clipboard_ops::write_text_to_clipboard("\n");
                std::thread::sleep(std::time::Duration::from_millis(20));
                restore_paste_target();
                let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
                if !paste_sync(shortcuts) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(60));
            }

            let expected = if copy_as_plain_text {
                crate::services::clipboard_ops::plain_text_for_item(item)
            } else {
                item.full_text.clone()
            };
            crate::services::clipboard_ops::write_item_to_clipboard(item, copy_as_plain_text);

            // --- Verify clipboard before pasting ---
            if item.content_type == ContentType::Image || item.content_type == ContentType::File {
                if !crate::services::clipboard_ops::verify_clipboard_files(300) {
                    log::warn!("batch_paste: file verification failed for item {}", item.id);
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
            } else if item.content_type != ContentType::File {
                if !crate::services::clipboard_ops::verify_clipboard_content(&expected, 300) {
                    log::warn!(
                        "batch_paste: text verification timed out for item {}",
                        item.id
                    );
                }
            } else {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }

            restore_paste_target();

            if i < n - 1 {
                let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
                if !paste_sync(shortcuts) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            } else {
                let shortcuts = std::sync::Arc::new(self.settings.paste_shortcuts.clone());
                paste_after_delay(shortcuts);
            }
        }
        // --- Restore clipboard recording — batch paste is complete. ---
        crate::platform::clipboard::mark_internal_clipboard_write(&self.skip_next);
        self.batch_pasting
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// Merge selected text items into one new entry (seamless concatenation, no separator).
    /// Returns the new item's ID so the UI can scroll to it.
    ///
    /// When all selected items are rich text with HTML content, the merged entry
    /// preserves rich formatting by concatenating the HTML body contents.
    /// Otherwise it falls back to plain-text concatenation of `full_text`.
    pub fn merge_selected_items(&mut self) -> Option<i64> {
        if self.selected_ids.len() < 2 {
            return None;
        }

        // Preserve the explicit selection order. The list is usually sorted by
        // newest first, which can differ from the user's merge order.
        let items: Vec<&ClipboardItem> = self
            .selected_ids
            .iter()
            .filter_map(|id| self.items.iter().find(|item| item.id == *id))
            .collect();

        if items.len() < 2 {
            return None;
        }
        if !items.iter().all(|item| item_can_be_merged(item)) {
            log::warn!("merge_selected_items: selected items include non-text or empty content");
            return None;
        }

        let now = chrono::Utc::now();

        // ── Check whether all items are rich text with HTML ──
        let all_rich = items.iter().all(|item| {
            item.content_type == ContentType::RichText
                && !item.rich_data.is_empty()
                && RichData::from_json(&item.rich_data).html.is_some()
        });

        let (content_type, merged_text, rich_data, hash) = if all_rich {
            // ── Rich text path: merge HTML body contents ──
            let bodies: Vec<String> = items
                .iter()
                .map(|item| {
                    let rich = RichData::from_json(&item.rich_data);
                    let html = rich.html.as_deref().unwrap_or("");
                    extract_html_body(html)
                })
                .collect();
            let merged_body = bodies.concat();
            let merged_html = format!(
                "<!DOCTYPE html>\n<html>\n<head><meta charset=\"utf-8\"></head>\n<body>\n{merged_body}\n</body>\n</html>"
            );
            let merged_plain = item_texts_for_merge(&items);

            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&"merge", &mut hasher);
            std::hash::Hash::hash(&now.timestamp_nanos_opt(), &mut hasher);
            std::hash::Hash::hash(&self.selected_ids, &mut hasher);
            std::hash::Hash::hash(&merged_html, &mut hasher);
            let hash = std::hash::Hasher::finish(&hasher);

            let rd = RichData {
                html: Some(merged_html),
                ..Default::default()
            };

            (ContentType::RichText, merged_plain, rd.to_json(), hash)
        } else {
            // ── Plain-text path: concatenate full_text ──
            let merged = item_texts_for_merge(&items);

            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&"merge", &mut hasher);
            std::hash::Hash::hash(&now.timestamp_nanos_opt(), &mut hasher);
            std::hash::Hash::hash(&self.selected_ids, &mut hasher);
            std::hash::Hash::hash(&merged, &mut hasher);
            let hash = std::hash::Hasher::finish(&hasher);

            (ContentType::PlainText, merged, String::new(), hash)
        };

        let text_size = merged_text.chars().count() as i64;
        let item = ClipboardItem {
            id: 0,
            content_type,
            meta_type: String::new(),
            full_text: merged_text,
            content_hash: hash,
            created_at: now,
            updated_at: now,
            image_path: String::new(),
            image_width: 0,
            image_height: 0,
            rich_data,
            file_data: String::new(),
            is_favorite: false,
            note: String::new(),
            source_app_name: String::new(),
            source_app_icon: String::new(),
            size: text_size,
            transfer_badges: vec![],
            custom_hotkey: String::new(),
            custom_hotkey_format: String::new(),
            existence_observed_at: String::new(),
        };

        // Write to DB.
        if let Err(e) = self.db.upsert(&item) {
            log::error!("merge_selected_items: upsert failed: {e}");
            return None;
        }

        // Retrieve the auto-generated ID.
        let new_id = match self.db.get_by_hash(hash) {
            Ok(Some(item)) => item.id,
            other => {
                log::error!("merge_selected_items: get_by_hash returned {other:?}");
                return None;
            }
        };

        let merged_count = items.len();

        // Mark sync dirty and refresh the in-memory list.
        self.sync_dirty
            .store(true, std::sync::atomic::Ordering::SeqCst);
        self.reload_items();

        // Clear multi-selection, select the new item.
        self.select_single(new_id);

        log::info!(
            "merge_selected_items: merged {merged_count} items → id={new_id} ({text_size} chars)"
        );

        Some(new_id)
    }

    pub fn can_merge_selected_items(&self) -> bool {
        if self.selected_ids.len() < 2 {
            return false;
        }

        let mut count = 0;
        for item in self
            .selected_ids
            .iter()
            .filter_map(|id| self.items.iter().find(|item| item.id == *id))
        {
            if !item_can_be_merged(item) {
                return false;
            }
            count += 1;
        }

        count >= 2
    }

    /// Update the note field for a clipboard item.
    /// Writes to DB (includes updated_at) and syncs the in-memory items list.
    ///
    /// The note is trimmed first: an all-whitespace note is stored as empty
    /// like every other note check expects, instead of a stray space making the
    /// row count as curated — which would exempt it from the retention window,
    /// the item limit and the stale-item cleanup for good.
    pub fn update_note(&mut self, id: i64, note: &str) {
        let note = note.trim();
        let mark_dirty = self
            .items
            .iter()
            .find(|it| it.id == id)
            .is_some_and(|item| self.should_mark_sync_dirty(item));
        match self.db.update_note(id, note) {
            Ok(_) => {
                if mark_dirty {
                    self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
                }
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.note = note.to_string();
                    item.updated_at = chrono::Utc::now();
                }
            }
            Err(e) => log::error!("update_note({id}): {e}"),
        }
    }

    /// Set or update the custom hotkey for a clipboard item.
    pub fn update_item_hotkey(&mut self, id: i64, hotkey: &str, format: &str) {
        match self.db.set_item_hotkey(id, hotkey, format) {
            Ok(_) => {
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.custom_hotkey = hotkey.to_string();
                    item.custom_hotkey_format = format.to_string();
                }
                self.refresh_titlebar_filter_availability();
            }
            Err(e) => log::error!("update_item_hotkey({id}): {e}"),
        }
    }

    /// Clear the custom hotkey for a clipboard item.
    pub fn clear_item_hotkey(&mut self, id: i64) {
        match self.db.clear_item_hotkey(id) {
            Ok(_) => {
                if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                    item.custom_hotkey.clear();
                    item.custom_hotkey_format.clear();
                }
                self.refresh_titlebar_filter_availability();
            }
            Err(e) => log::error!("clear_item_hotkey({id}): {e}"),
        }
    }

    /// Get the paste format for a specific item's custom hotkey.
    pub fn get_item_hotkey_format(&self, id: i64) -> crate::core::types::HotkeyPasteFormat {
        self.items
            .iter()
            .find(|i| i.id == id)
            .and_then(|item| {
                if item.custom_hotkey_format.is_empty() {
                    None
                } else {
                    serde_json::from_str(&item.custom_hotkey_format).ok().or(
                        match item.custom_hotkey_format.as_str() {
                            "Default" => Some(crate::core::types::HotkeyPasteFormat::Default),
                            "PlainText" => Some(crate::core::types::HotkeyPasteFormat::PlainText),
                            "ImageBitmap" => {
                                Some(crate::core::types::HotkeyPasteFormat::ImageBitmap)
                            }
                            "ImagePath" => Some(crate::core::types::HotkeyPasteFormat::ImagePath),
                            "OcrText" => Some(crate::core::types::HotkeyPasteFormat::OcrText),
                            "FilePath" => Some(crate::core::types::HotkeyPasteFormat::FilePath),
                            "Rgb" => Some(crate::core::types::HotkeyPasteFormat::Rgb),
                            "Hex" => Some(crate::core::types::HotkeyPasteFormat::Hex),
                            _ => None,
                        },
                    )
                }
            })
            .unwrap_or_default()
    }

    /// Toggle favorite status for a single item.
    ///
    /// # Tombstones (sync)
    /// - Favorited → unfavorited: records `unfavorited_items` tombstone
    /// - Unfavorited → favorited: removes existing `unfavorited_items` tombstone
    /// - Sets `sync_dirty = true`
    ///
    /// # Incremental update
    /// Updates `item.is_favorite` and `item.updated_at` in `self.items` directly,
    /// unless the favorites filter is active or favorites-first search reordering
    /// applies (both need a full reload for accurate results).
    pub fn toggle_favorite(&mut self, id: i64) {
        let needs_full_refresh = self.filters.is_favorites_active()
            || (self.settings.search_favorites_first && self.filters.has_keyword());

        // Read current state before toggling (needed for tombstone direction)
        let item = match self.db.get_by_id(id) {
            Ok(Some(item)) => item,
            Ok(None) => {
                log::warn!("toggle_favorite({id}): item not found");
                return;
            }
            Err(e) => {
                log::error!("toggle_favorite({id}): {e}");
                return;
            }
        };
        let was_fav = item.is_favorite;
        let hash = item.content_hash;

        if let Err(e) = self.db.toggle_favorite(id) {
            log::error!("toggle_favorite({id}): {e}");
            return;
        }

        // --- Tombstone management ---
        if was_fav {
            // --- Was favorited, now unfavorited — record tombstone ---
            let now = chrono::Utc::now().to_rfc3339();
            let device = crate::services::backends::local_folder::hostname();
            if let Err(e) = self.db.record_unfavorite(hash, &now, &device) {
                log::error!("record_unfavorite({hash}): {e}");
            }
        } else {
            // --- Was unfavorited, now favorited — remove tombstone ---
            if let Err(e) = self.db.remove_unfavorite(hash) {
                log::error!("remove_unfavorite({hash}): {e}");
            }
        }

        self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();

        if needs_full_refresh {
            self.reload_items();
            self.clear_selection();
        } else {
            // --- Incremental update: flip is_favorite + bump updated_at ---
            if let Some(item) = self.items.iter_mut().find(|it| it.id == id) {
                item.is_favorite = !item.is_favorite;
                item.updated_at = chrono::Utc::now();
            }
            self.refresh_titlebar_filter_availability();
        }
    }

    /// Apply quick-window mutations to both list views, including an active
    /// independent filter or keyword search.
    pub fn quick_toggle_item_favorite(&mut self, id: i64) {
        self.toggle_favorite(id);
        self.reload_items();
    }

    /// Delete a single item and record deletion tombstone for sync.
    ///
    /// # Tombstones (sync)
    /// - Records `deleted_items` tombstone with content_hash, timestamp, device_name
    /// - Sets `sync_dirty = true`
    ///
    /// # Side effects
    /// - Removes item from `self.items`
    /// - Removes id from `self.selected_ids`
    pub fn delete_item(&mut self, id: i64) {
        // Read item first to get content_hash for tombstone
        if let Ok(Some(item)) = self.db.get_by_id(id) {
            let hash = item.content_hash;
            let now = chrono::Utc::now().to_rfc3339();
            let device = crate::services::backends::local_folder::hostname();

            if let Err(e) = self.db.delete_item(id) {
                log::error!("delete_item({id}): {e}");
                return;
            }
            self.clear_deleted_file_transfer_association(&item);

            // Record deletion tombstone only for items in sync scope.
            // Image/file items are never synced; unfavorited items in
            // favorites-only mode have already left the sync scope via
            // the unfavorite tombstone.
            if self.should_mark_sync_dirty(&item) {
                if let Err(e) = self.db.record_item_deletion(hash, &now, &device) {
                    log::error!("record_item_deletion({hash}): {e}");
                }
                self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
            }
            // If this item had a custom hotkey, schedule it for unregistration.
            if !item.custom_hotkey.is_empty() {
                self.pending_hotkey_unregister.push(id);
                crate::services::poll_loop::wake();
            }
        } else {
            log::warn!("delete_item({id}): item not found");
            return;
        }

        // --- Remove from in-memory items and selection ---
        self.items.retain(|it| it.id != id);
        self.selected_ids.retain(|&sid| sid != id);
        self.refresh_titlebar_filter_availability();
    }

    /// Batch toggle favorite on all selected items.
    /// Loops selected_ids, applies the same toggle + tombstone logic per item.
    pub fn batch_toggle_favorite(&mut self) {
        let needs_full_refresh = self.filters.is_favorites_active()
            || (self.settings.search_favorites_first && self.filters.has_keyword());
        let now = chrono::Utc::now().to_rfc3339();
        let device = crate::services::backends::local_folder::hostname();
        let updated_at = chrono::Utc::now();

        let ids: Vec<i64> = self.selected_ids.clone();
        for &id in &ids {
            let item = match self.db.get_by_id(id) {
                Ok(Some(item)) => item,
                Ok(None) => {
                    log::warn!("batch toggle_favorite({id}): item not found");
                    continue;
                }
                Err(e) => {
                    log::error!("batch get_by_id({id}): {e}");
                    continue;
                }
            };
            let was_fav = item.is_favorite;
            let hash = item.content_hash;

            if let Err(e) = self.db.toggle_favorite(id) {
                log::error!("batch toggle_favorite({id}): {e}");
                continue;
            }

            if was_fav {
                if let Err(e) = self.db.record_unfavorite(hash, &now, &device) {
                    log::error!("batch record_unfavorite({hash}): {e}");
                }
            } else if let Err(e) = self.db.remove_unfavorite(hash) {
                log::error!("batch remove_unfavorite({hash}): {e}");
            }
        }

        if needs_full_refresh {
            self.reload_items();
            self.clear_selection();
        } else {
            // Incremental update: flip is_favorite + bump updated_at for each
            for id in &ids {
                if let Some(item) = self.items.iter_mut().find(|it| &it.id == id) {
                    item.is_favorite = !item.is_favorite;
                    item.updated_at = updated_at;
                }
            }
            self.refresh_titlebar_filter_availability();
        }

        self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
    }

    /// Batch delete all selected items.
    /// Records deletion tombstones only for items in sync scope.
    pub fn batch_delete(&mut self) {
        let now = chrono::Utc::now().to_rfc3339();
        let device = crate::services::backends::local_folder::hostname();

        // --- Collect hashes only for items in sync scope. ---
        let mut hashes: Vec<u64> = Vec::with_capacity(self.selected_ids.len());
        let mut has_sync_item = false;
        let selected_ids = self.selected_ids.clone();
        for id in selected_ids {
            if let Ok(Some(item)) = self.db.get_by_id(id) {
                let in_sync = self.should_mark_sync_dirty(&item);
                if in_sync {
                    has_sync_item = true;
                }
                match self.db.delete_item(id) {
                    Ok(_) => {
                        self.clear_deleted_file_transfer_association(&item);
                        if in_sync {
                            hashes.push(item.content_hash);
                        }
                        if !item.custom_hotkey.is_empty() {
                            self.pending_hotkey_unregister.push(id);
                crate::services::poll_loop::wake();
                        }
                    }
                    Err(e) => log::error!("batch delete_item({id}): {e}"),
                }
            }
        }

        // Record tombstones for sync
        for h in &hashes {
            if let Err(e) = self.db.record_item_deletion(*h, &now, &device) {
                log::error!("batch record_item_deletion({h}): {e}");
            }
        }

        if has_sync_item {
            self.sync_dirty.store(true, Ordering::SeqCst);
        crate::services::poll_loop::wake();
        }

        // --- Remove from in-memory items ---
        let ids = std::mem::take(&mut self.selected_ids);
        self.items.retain(|it| !ids.contains(&it.id));
        self.refresh_titlebar_filter_availability();
    }

    /// A transfer entry is considered local only while a local clipboard row
    /// owns its path. Removing that row must not delete the file or the remote
    /// object, but it does remove the hidden transfer backing association.
    fn clear_deleted_file_transfer_association(&mut self, deleted_item: &ClipboardItem) {
        if deleted_item.content_type != ContentType::File {
            return;
        }
        let deleted_paths = FileData::from_json(&deleted_item.file_data)
            .files
            .into_iter()
            .map(|file| file.path)
            .collect();
        self.clear_deleted_file_transfer_associations(deleted_paths);
    }

    /// Remove hidden local transfer associations for file paths deleted by a
    /// background maintenance task. Source files and remote objects are kept.
    pub fn clear_deleted_file_transfer_associations(&mut self, deleted_paths: Vec<String>) {
        let deleted_paths = deleted_paths
            .into_iter()
            .map(|path| transfer_path_key(&path))
            .collect::<HashSet<_>>();
        if deleted_paths.is_empty() {
            return;
        }

        let remaining_paths = self
            .db
            .get_original_file_items()
            .unwrap_or_default()
            .into_iter()
            .flat_map(|item| FileData::from_json(&item.file_data).files)
            .map(|file| transfer_path_key(&file.path))
            .collect::<HashSet<_>>();
        let unreferenced_paths = deleted_paths
            .difference(&remaining_paths)
            .cloned()
            .collect::<HashSet<_>>();
        if unreferenced_paths.is_empty() {
            return;
        }

        let hashes = self
            .db
            .get_transfer_items()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|item| {
                let file_data = FileData::from_json(&item.file_data);
                file_data
                    .files
                    .iter()
                    .any(|file| unreferenced_paths.contains(&transfer_path_key(&file.path)))
                    .then_some(file_data.remote_hash)
            })
            .filter(|hash| !hash.is_empty())
            .collect::<HashSet<_>>();
        for hash in hashes {
            if let Err(error) = self.db.delete_transfer_by_hash(&hash) {
                log::warn!("delete local transfer association {hash}: {error}");
                continue;
            }
            if let Some(entry) = self
                .transfer_entries
                .iter_mut()
                .find(|entry| entry.entry.hash == hash)
            {
                entry.is_local = false;
                entry.local_path = None;
            }
        }
    }
}

fn transfer_path_key(path: &str) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| std::path::PathBuf::from(path))
}

/// Cheap identity of a file: its length plus its mtime. `None` when it cannot
/// be stat-ed — gone, or unreadable.
fn file_stamp(path: &std::path::Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()))
}

/// File extension a text entry is handed to the shell under.
///
/// The shell picks the application from the extension, so an entry goes out in
/// the format it actually holds: an HTML entry as a document, markdown as
/// markdown, everything else — including RTF, whose stored text is the plain
/// text the editor panel edits — as plain text.
fn editor_file_extension(editor_type: &str) -> &'static str {
    match editor_type {
        "html" => "html",
        "markdown" => "md",
        _ => "txt",
    }
}

/// Text handed to the system editor when a text entry is opened externally.
///
/// HTML entries keep their markup in `rich_data` while `full_text` holds only
/// the visible text; the edit panel edits the markup, so opening the entry in
/// another editor has to hand over the same document.
fn editor_text(item: &ClipboardItem) -> String {
    if item.display_kind() == crate::core::types::DisplayKind::Html {
        let rich = RichData::from_json(&item.rich_data);
        if let Some(html) = rich.html {
            if !html.trim().is_empty() {
                return html;
            }
        }
    }
    item.full_text.clone()
}

fn open_system_target(target: &str) {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;

        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let target_utf16: Vec<u16> = target.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let ret = ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                target_utf16.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOW,
            );
            // ShellExecuteW returns a value > 32 on success; <= 32 is an error.
            if (ret as isize) <= 32 {
                log::error!(
                    "ShellExecuteW failed for '{}': error code {}",
                    target,
                    ret as isize,
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(target).spawn();
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

fn reveal_file_location(path: &str) {
    #[cfg(target_os = "windows")]
    {
        use windows_sys::Win32::UI::Shell::ShellExecuteW;
        use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOW;

        let operation: Vec<u16> = "open\0".encode_utf16().collect();
        let explorer: Vec<u16> = "explorer\0".encode_utf16().collect();
        let arg = format!("/select,\"{}\"", path);
        let arg_utf16: Vec<u16> = arg.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                operation.as_ptr(),
                explorer.as_ptr(),
                arg_utf16.as_ptr(),
                std::ptr::null(),
                SW_SHOW,
            );
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn();
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        if let Some(parent) = std::path::Path::new(path).parent() {
            let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
        }
    }
}

/// Extract body content from an HTML string for merging.
///
/// If the HTML has `<body>…</body>` tags, returns the inner content;
/// otherwise returns the input as-is.
fn extract_html_body(html: &str) -> String {
    let lower = html.to_lowercase();
    if let Some(body_start) = lower.find("<body") {
        if let Some(tag_end) = html[body_start..].find('>') {
            let content_start = body_start + tag_end + 1;
            if let Some(body_end) = lower[content_start..].find("</body>") {
                return html[content_start..content_start + body_end]
                    .trim()
                    .to_string();
            }
        }
    }
    html.trim().to_string()
}

/// Concatenate the `full_text` of all items (no separator).
fn item_texts_for_merge(items: &[&ClipboardItem]) -> String {
    items.iter().map(|item| item.full_text.as_str()).collect()
}

// --- ── Transfer station methods ── ---

impl AppState {
    pub fn transfer_available(&self) -> bool {
        self.settings.transfer_station_enabled
            && self.settings.sync_backends.iter().any(|backend| {
                backend.enabled
                    && (self.settings.transfer_backend_id.is_empty()
                        || backend.id == self.settings.transfer_backend_id)
            })
    }

    /// Toggle the transfer station view. Returns `false` when the station
    /// could not be activated (no enabled matching backend); the caller must
    /// not switch pages or record a return view in that case.
    pub fn toggle_transfer_filter(&mut self) -> bool {
        if !self.transfer_filter_active && !self.transfer_available() {
            self.toast_message = Some(I18nKey::TransferNoBackend.text().into());
            return false;
        }
        self.transfer_filter_active = !self.transfer_filter_active;
        if self.transfer_filter_active {
            // Only the explicit refresh triggered by entering the transfer view
            // shows the global loading indicator. Periodic polling stays silent.
            self.transfer_refreshing = true;
            self.queue_transfer_command(
                crate::services::transfer_station::TransferCommand::Refresh,
            );
        } else {
            self.transfer_refreshing = false;
            self.pending_transfer_commands.retain(|command| {
                !matches!(
                    command,
                    crate::services::transfer_station::TransferCommand::Refresh
                )
            });
            // Re-apply the current search term to the database-backed list.
            self.reload_items();
        }
        true
    }

    pub fn queue_daily_transfer_cleanup(&mut self) {
        if !self.pending_transfer_commands.iter().any(|command| {
            matches!(
                command,
                crate::services::transfer_station::TransferCommand::Cleanup
            )
        }) {
            self.queue_transfer_command(
                crate::services::transfer_station::TransferCommand::Cleanup,
            );
        }
    }

    fn queue_transfer_command(
        &mut self,
        command: crate::services::transfer_station::TransferCommand,
    ) {
        self.pending_transfer_commands.push_back(command);
        crate::services::poll_loop::wake();
        self.transfer_busy = true;
    }

    #[allow(dead_code)] // Retained for the clipboard upload action when it is exposed again.
    pub fn upload_to_transfer_station(&mut self, item_id: i64) {
        if !self.transfer_available() {
            self.toast_message = Some(I18nKey::TransferNoBackend.text().into());
            return;
        }
        let item = match self.db.get_by_id(item_id).ok().flatten() {
            Some(item) => item,
            None => {
                self.toast_message = Some(I18nKey::TransferNotFile.text().into());
                return;
            }
        };
        if item.content_type == ContentType::File {
            let file_data = FileData::from_json(&item.file_data);
            if file_data.is_transfer() || !file_data.remote_hash.is_empty() {
                self.toast_message = Some(I18nKey::TransferAlreadyUploaded.text().into());
                return;
            }
            if file_data.files.len() != 1 {
                self.toast_message = Some(I18nKey::TransferSingleFileOnly.text().into());
                return;
            }
            let file = &file_data.files[0];
            if file.is_dir || !std::path::Path::new(&file.path).is_file() {
                self.toast_message = Some(I18nKey::TransferInvalidPath.text().into());
                return;
            }
            if !self.pending_transfer_uploads.insert(file.path.clone()) {
                return;
            }
            self.queue_transfer_command(
                crate::services::transfer_station::TransferCommand::Upload {
                    source_path: file.path.clone(),
                    file_name: file.name.clone(),
                },
            );
            return;
        }
        let (source_path, file_name) = match item.content_type {
            ContentType::Image if !item.image_path.is_empty() => {
                let path = std::path::PathBuf::from(&item.image_path);
                let extension = path
                    .extension()
                    .and_then(|value| value.to_str())
                    .unwrap_or("png")
                    .to_owned();
                (
                    path,
                    format!("clipboard-image-{:x}.{extension}", item.content_hash),
                )
            }
            ContentType::Image => {
                self.toast_message = Some(I18nKey::TransferInvalidPath.text().into());
                return;
            }
            ContentType::PlainText | ContentType::RichText => {
                let path = crate::core::paths::transfer_cache_dir()
                    .join(format!("clipboard-text-{}.txt", item.id));
                if let Some(parent) = path.parent() {
                    if let Err(error) = std::fs::create_dir_all(parent) {
                        log::warn!("transfer station: failed to create text cache: {error}");
                        self.toast_message = Some(I18nKey::TransferInvalidPath.text().into());
                        return;
                    }
                }
                if let Err(error) = std::fs::write(&path, &item.full_text) {
                    log::warn!("transfer station: failed to cache clipboard text: {error}");
                    self.toast_message = Some(I18nKey::TransferInvalidPath.text().into());
                    return;
                }
                (path, format!("clipboard-text-{}.txt", item.id))
            }
            _ => {
                self.toast_message = Some(I18nKey::TransferNotFile.text().into());
                return;
            }
        };
        if !source_path.is_file() {
            self.toast_message = Some(I18nKey::TransferInvalidPath.text().into());
            return;
        }
        if !self
            .pending_transfer_uploads
            .insert(source_path.to_string_lossy().into_owned())
        {
            return;
        }
        self.queue_transfer_command(crate::services::transfer_station::TransferCommand::Upload {
            source_path: source_path.to_string_lossy().into_owned(),
            file_name,
        });
    }

    pub fn download_transfer_entry(&mut self, hash: &str) {
        if self.pending_transfer_downloads.contains(hash) {
            return;
        }
        let Some(entry) = self
            .transfer_entries
            .iter()
            .find(|resolved| resolved.entry.hash == hash)
            .map(|resolved| resolved.entry.clone())
        else {
            self.toast_message = Some(I18nKey::TransferEntryExpired.text().into());
            return;
        };
        self.pending_transfer_downloads.insert(hash.to_string());
        self.queue_transfer_command(
            crate::services::transfer_station::TransferCommand::Download { entry },
        );
    }

    pub fn delete_transfer_entries(&mut self, hashes: &[String]) {
        let entries = hashes
            .iter()
            .filter_map(|hash| {
                self.transfer_entries
                    .iter()
                    .find(|resolved| resolved.entry.hash == *hash)
                    .map(|resolved| resolved.entry.clone())
            })
            .collect::<Vec<_>>();
        for entry in entries {
            self.queue_transfer_command(
                crate::services::transfer_station::TransferCommand::Delete { entry },
            );
        }
    }

    pub fn delete_transfer_entry(&mut self, hash: &str) {
        let Some(entry) = self
            .transfer_entries
            .iter()
            .find(|resolved| resolved.entry.hash == hash)
            .map(|resolved| resolved.entry.clone())
        else {
            self.toast_message = Some(I18nKey::TransferEntryExpired.text().into());
            return;
        };
        self.queue_transfer_command(crate::services::transfer_station::TransferCommand::Delete {
            entry,
        });
    }

    /// Queue a pin/unpin command for a transfer entry. Duplicate clicks for the
    /// same hash are ignored while the first command is still in flight; the
    /// remote manifest remains the single source of truth for the final state.
    pub fn set_transfer_entry_pinned(&mut self, hash: &str, pinned: bool) {
        if self.pending_transfer_pin_updates.contains(hash) {
            return;
        }
        let Some(entry) = self
            .transfer_entries
            .iter()
            .find(|resolved| resolved.entry.hash == hash)
            .map(|resolved| resolved.entry.clone())
        else {
            self.toast_message = Some(I18nKey::TransferEntryExpired.text().into());
            return;
        };
        self.pending_transfer_pin_updates.insert(hash.to_string());
        self.queue_transfer_command(
            crate::services::transfer_station::TransferCommand::SetPinned { entry, pinned },
        );
    }

    pub fn open_transfer_location(&self, path: &str) {
        if !std::path::Path::new(path).is_file() {
            return;
        }
        let path = path.to_string();
        std::thread::spawn(move || reveal_file_location(&path));
    }

    /// Get visible items based on current filter mode.
    /// In transfer mode, returns converted manifest entries (keyword-filtered
    /// on the remote file name — never touching the DB). Otherwise returns DB items.
    pub fn visible_items(&self) -> Vec<ClipboardItem> {
        if self.transfer_filter_active {
            let terms = self.filters.keyword_terms();
            let retention_days = self.settings.transfer_retention_days;
            self.transfer_entries
                .iter()
                .filter(|re| {
                    terms.is_empty()
                        || crate::core::search::text_matches_all_terms(&re.entry.name, &terms)
                })
                .map(|re| {
                    let uploaded_at: chrono::DateTime<chrono::Utc> =
                        chrono::DateTime::parse_from_rfc3339(&re.entry.uploaded_at)
                            .map(|dt| dt.with_timezone(&chrono::Utc))
                            .unwrap_or_else(|_| chrono::Utc::now());
                    // Determine status tags based on is_local
                    let mut status_tags =
                        if self.pending_transfer_downloads.contains(&re.entry.hash) {
                            vec![TransferBadge {
                                uid: TRANSFER_STATUS_DOWNLOADING_UID.into(),
                                updated_at: String::new(),
                            }]
                        } else if re.is_local {
                            vec![TransferBadge {
                                uid: TRANSFER_STATUS_LOCAL_UID.into(),
                                updated_at: String::new(),
                            }]
                        } else {
                            vec![TransferBadge {
                                uid: TRANSFER_STATUS_CLOUD_UID.into(),
                                updated_at: String::new(),
                            }]
                        };
                    // Pinned marker + effective expiration metadata live only on
                    // these in-memory virtual items; the remote manifest stays
                    // the single source of truth (no DB persistence).
                    if re.entry.pinned {
                        status_tags.push(TransferBadge {
                            uid: TRANSFER_STATUS_PINNED_UID.into(),
                            updated_at: String::new(),
                        });
                    }
                    status_tags.push(TransferBadge {
                        uid: TRANSFER_STATUS_RETENTION_UID.into(),
                        updated_at: crate::core::transfer_types::effective_expiration(
                            &re.entry,
                            retention_days,
                        )
                        .map(|expires| expires.to_rfc3339())
                        .unwrap_or_default(),
                    });
                    ClipboardItem {
                        id: transfer_item_id(&re.entry.hash),
                        content_type: ContentType::File,
                        full_text: re.entry.name.clone(),
                        content_hash: 0,
                        created_at: uploaded_at,
                        updated_at: uploaded_at,
                        image_path: String::new(),
                        image_width: 0,
                        image_height: 0,
                        rich_data: String::new(),
                        file_data: FileData {
                            files: vec![crate::core::types::FileInfo {
                                name: re.entry.name.clone(),
                                path: re.local_path.clone().unwrap_or_default(),
                                is_dir: false,
                            }],
                            transfer: true,
                            remote_hash: re.entry.hash.clone(),
                        }
                        .to_json(),
                        is_favorite: false,
                        note: String::new(),
                        source_app_name: String::new(),
                        source_app_icon: String::new(),
                        size: re.entry.size as i64,
                        transfer_badges: status_tags,
                        meta_type: "transfer".to_string(),
                        custom_hotkey: String::new(),
                        custom_hotkey_format: String::new(),
                        existence_observed_at: String::new(),
                    }
                })
                .collect()
        } else {
            // Transfer records persist local cache/original paths in the shared
            // clipboard table, but they are internal backing records rather than
            // ordinary clipboard history. Render them only through the dedicated
            // transfer view above, otherwise an uploaded file appears twice.
            self.items
                .iter()
                .filter(|item| {
                    item.content_type != ContentType::File
                        || !FileData::from_json(&item.file_data).is_transfer()
                })
                .cloned()
                .collect()
        }
    }
}

fn transfer_item_id(hash: &str) -> i64 {
    let value = u64::from_str_radix(hash.get(..15).unwrap_or_default(), 16).unwrap_or(1);
    -(value.max(1) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    fn make_item(
        id: i64,
        content_type: ContentType,
        is_favorite: bool,
        full_text: &str,
    ) -> ClipboardItem {
        let mut item = ClipboardItem::new_text(id, full_text, content_type, None, None);
        item.content_hash = 0x100 + id as u64;
        item.is_favorite = is_favorite;
        item.size = full_text.len() as i64;
        item
    }

    fn backend_config(id: &str, enabled: bool) -> crate::core::settings::BackendConfig {
        crate::core::settings::BackendConfig {
            id: id.to_owned(),
            enabled,
            backend_type: "local_folder".into(),
            name: "test".into(),
            folder_path: String::new(),
            device_name: String::new(),
            last_sync_at: String::new(),
            last_item_count: 0,
            sync_interval_secs: None,
            webdav_url: String::new(),
            webdav_root_url: String::new(),
            webdav_path: String::new(),
            webdav_username: String::new(),
            webdav_password: String::new(),
        }
    }

    fn test_state() -> (AppState, Arc<AtomicBool>) {
        let settings = AppSettings {
            db_path: ":memory:".into(),
            ..Default::default()
        };
        let mut state = AppState::new(settings, true);
        state.db = Database::open(":memory:").unwrap();
        state.history_paging.batch = state.query_limit();
        state.reset_history_paging();
        state.filters = ClipboardFilters::default();
        let dirty = state.sync_dirty.clone();
        (state, dirty)
    }

    fn paged_state() -> AppState {
        let (mut state, _) = test_state();
        state.history_paging.batch = HISTORY_PAGE_SIZE;
        state.reset_history_paging();
        state
    }

    #[test]
    fn history_pages_keep_only_previews_and_leave_full_database_content_intact() {
        let mut state = paged_state();
        let text = "x".repeat(32_000);
        let item = ClipboardItem::new_text(0, &text, ContentType::PlainText, None, None);
        state.db.upsert(&item).unwrap();
        state.reload_items();
        assert_eq!(state.items.len(), 1);
        assert!(state.items[0].full_text.len() <= LIST_FULL_TEXT_LIMIT);
        assert_eq!(state.db.get_by_id(state.items[0].id).unwrap().unwrap().full_text, text);
    }

    #[test]
    fn history_pages_append_in_order_and_stop_after_partial_last_page() {
        let mut state = paged_state();
        for i in 0..137 {
            insert_item_at_age(&mut state, 1000 + i, false, &format!("row {i}"), i + 1);
        }
        state.reload_items();
        assert_eq!(state.items.len(), 50);
        let first = state.items.iter().map(|i| i.id).collect::<Vec<_>>();
        let old_token = state.history_page_token().unwrap();
        assert!(state.load_more_history(old_token));
        assert_eq!(state.items.len(), 100);
        assert_eq!(state.items[..50].iter().map(|i| i.id).collect::<Vec<_>>(), first);
        assert!(!state.load_more_history(old_token), "stale frame must not append a second page");
        assert!(state.load_more_history(state.history_page_token().unwrap()));
        assert_eq!(state.items.len(), 137);
        assert!(state.history_page_token().is_none());
        assert_eq!(state.items.iter().map(|i| i.id).collect::<HashSet<_>>().len(), 137);
        assert_eq!(item_texts(&state), (0..137).map(|i| format!("row {i}")).collect::<Vec<_>>());
        state.set_main_window_visible(false);
        assert!(state.items.is_empty());
        assert!(!state.load_more_history(old_token));
    }

    #[test]
    fn history_pages_continue_past_the_old_two_hundred_row_limit() {
        let mut state = paged_state();
        state.settings.max_items = 0;
        for i in 0..251 { insert_item_at_age(&mut state, i + 1, false, &format!("row {i}"), i + 1); }
        state.reload_items();
        assert_eq!(state.items.len(), 50);
        while let Some(token) = state.history_page_token() { state.load_more_history(token); }
        assert_eq!(state.items.len(), 251);
        state.set_main_window_visible(false);
        state.set_main_window_visible(true);
        state.reload_items();
        assert_eq!(state.items.len(), 50);
    }

    #[test]
    fn history_pages_skip_internal_transfer_batches_in_browsing_and_search() {
        let mut state = paged_state();
        for i in 0..70 {
            let mut item = make_item(i + 1, ContentType::File, false, &format!("needle backing {i}"));
            item.meta_type = "transfer".into();
            item.file_data = FileData { files: Vec::new(), transfer: true,
                remote_hash: format!("{i:064x}") }.to_json();
            let at = chrono::Utc::now() - chrono::Duration::seconds(i + 1);
            item.created_at = at; item.updated_at = at;
            state.db.upsert(&item).unwrap();
        }
        for i in 0..65 { insert_item_at_age(&mut state, i + 1000, false, &format!("needle history {i}"), i + 1000); }
        state.reload_items();
        assert_eq!(state.visible_items().len(), 50);
        state.load_more_history(state.history_page_token().unwrap());
        assert_eq!(state.items.len(), 65);
        assert!(state.history_page_token().is_none());
        state.filters.set_keyword("needle");
        state.reload_items();
        assert_eq!(state.visible_items().len(), 50);
        state.load_more_history(state.history_page_token().unwrap());
        assert_eq!(state.items.len(), 65);
        assert!(state.items.iter().all(|item| item.content_type != ContentType::File));
    }

    #[test]
    fn history_pages_reset_after_filter_change_and_do_not_reuse_old_offsets() {
        let mut state = paged_state();
        for i in 0..130 {
            insert_item_at_age(&mut state, 1000 + i, i % 3 == 0, &format!("row {i}"), i + 1);
        }
        state.reload_items();
        state.load_more_history(state.history_page_token().unwrap());
        assert_eq!(state.items.len(), 100);
        let stale = state.history_page_token().unwrap();
        state.filters.toggle_favorites_only();
        state.reload_items();
        assert_eq!(state.items.len(), 44);
        assert!(state.items.iter().all(|i| i.is_favorite));
        assert!(!state.load_more_history(stale));
        state.filters.toggle_favorites_only();
        state.reload_items();
        assert_eq!(state.items.len(), 50);
        state.load_more_history(state.history_page_token().unwrap());
        state.settings.sort_by_created = !state.settings.sort_by_created;
        state.reload_items();
        assert_eq!(state.items.len(), 50);
    }

    #[test]
    fn history_pages_keep_full_content_search_and_older_favorites_first() {
        let mut state = paged_state();
        for i in 0..120 {
            insert_item_at_age(&mut state, 1000 + i, false, &format!("needle {i}"), i + 1);
        }
        let favorite = insert_item_at_age(&mut state, 9000, true, "needle favorite", 1000);
        state.settings.search_favorites_first = true;
        state.filters.set_keyword("needle");
        state.reload_items();
        assert_eq!(state.items.len(), 50);
        assert_eq!(state.items[0].id, favorite);
        let prefix = state.items.iter().map(|i| i.id).collect::<Vec<_>>();
        while let Some(token) = state.history_page_token() { state.load_more_history(token); }
        assert_eq!(state.items.len(), 121);
        assert_eq!(state.items[..50].iter().map(|i| i.id).collect::<Vec<_>>(), prefix);
        assert_eq!(state.items.iter().map(|i| i.id).collect::<HashSet<_>>().len(), 121);
    }

    #[test]
    fn history_pages_rebase_after_same_connection_and_background_writes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let settings = AppSettings { db_path: path.to_string_lossy().into_owned(), ..Default::default() };
        let mut state = AppState::new(settings, true);
        for i in 0..130 { insert_item_at_age(&mut state, i + 1, false, &format!("row {i}"), i + 1); }
        state.reload_items();
        let external = Database::open(path.to_str().unwrap()).unwrap();
        let item = ClipboardItem::new_text(0, "new external row", ContentType::PlainText, None, None);
        external.upsert(&item).unwrap();
        state.load_more_history(state.history_page_token().unwrap());
        assert_eq!(state.items.len(), 100);
        assert!(state.items.iter().any(|i| i.content_hash == item.content_hash));
        insert_item_at_age(&mut state, 9000, false, "same connection row", 0);
        state.load_more_history(state.history_page_token().unwrap());
        assert_eq!(state.items.len(), 132);
        assert_eq!(state.items.iter().map(|i| i.id).collect::<HashSet<_>>().len(), 132);
        assert!(state.items.iter().any(|i| i.full_text == "same connection row"));
    }

    #[test]
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn history_pages_skip_foreign_only_pages_without_stopping_early() {
        let mut state = paged_state();
        state.settings.filter_foreign_paths = true;
        #[cfg(target_os = "windows")]
        let (foreign, native) = ("/usr/share/foreign.txt", r"C:\local");
        #[cfg(target_os = "macos")]
        let (foreign, native) = (r"C:\foreign.txt", "/Users/local");
        for i in 0..70 { insert_path_item_at_age(&mut state, i + 1, &format!("{foreign}{i}"), i + 1); }
        for i in 0..65 { insert_path_item_at_age(&mut state, i + 1000, &format!("{native}{i}"), i + 1000); }
        state.reload_items();
        assert_eq!(state.items.len(), 50);
        state.load_more_history(state.history_page_token().unwrap());
        assert_eq!(state.items.len(), 65);
        assert!(state.items.iter().all(|i| crate::core::types::path_is_native(&i.full_text)));
        assert!(state.history_page_token().is_none());
    }

    #[test]
    fn silent_start_and_hidden_refresh_leave_history_unloaded() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.db");
        let item = ClipboardItem::new_text(0, "startup history", ContentType::PlainText, None, None);
        {
            let db = Database::open(path.to_str().unwrap()).unwrap();
            db.upsert(&item).unwrap();
        }
        let settings = AppSettings { db_path: path.to_string_lossy().into_owned(), ..Default::default() };
        let mut state = AppState::new(settings.clone(), false);
        assert!(state.items.is_empty());
        for _ in 0..3 { state.reload_items(); }
        assert!(state.items.is_empty());
        assert!(state.needs_reload.load(Ordering::Acquire));
        assert!(state.db.get_by_hash(item.content_hash).unwrap().is_some());
        state.set_main_window_visible(true);
        state.reload_items();
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].full_text, "startup history");
        assert!(!state.needs_reload.load(Ordering::Acquire));
        state.set_main_window_visible(false);
        state.clear_items();
        state.reload_items();
        assert!(state.items.is_empty());
        assert!(state.needs_reload.load(Ordering::Acquire));
        let visible = AppState::new(settings, true);
        assert_eq!(visible.items.len(), 1);
    }

    #[test]
    fn favorites_refresh_does_not_repopulate_hidden_main_history() {
        let (mut state, _) = test_state();
        insert_item_at_age(&mut state, 1, false, "regular history", 1);
        let favorite = insert_item_at_age(&mut state, 2, true, "favorite", 2);
        state.set_main_window_visible(false);
        state.set_quick_window_visible(true);
        state.reload_items();
        assert!(state.items.is_empty());
        assert_eq!(state.quick_items().iter().map(|i| i.id).collect::<Vec<_>>(), vec![favorite]);
        state.set_quick_window_visible(false);
        state.clear_items();
        state.reload_items();
        assert!(state.items.is_empty());
        assert!(state.quick_items().is_empty());
    }

    #[test]
    fn favorite_import_preserves_existing_rich_text_and_notes() {
        let (mut state, _) = test_state();
        let item = ClipboardItem::new_text(
            0,
            "收藏文字",
            ContentType::RichText,
            None,
            Some(&RichData {
                html: Some("<b>收藏文字</b>".into()),
                ..Default::default()
            }),
        );
        state.db.upsert(&item).unwrap();
        let id = state.db.get_by_hash(item.content_hash).unwrap().unwrap().id;
        state.db.update_note(id, "保留备注").unwrap();
        let plain = ClipboardItem::new_text(0, "收藏文字", ContentType::PlainText, None, None);
        assert_eq!(state.import_favorites(vec![plain]).unwrap(), 1);
        let saved = state.db.get_by_id(id).unwrap().unwrap();
        assert!(saved.is_favorite);
        assert_eq!(saved.content_type, ContentType::RichText);
        assert_eq!(saved.note, "保留备注");
    }

    #[test]
    fn folder_path_favorite_migrates_legacy_file_entry() {
        let (mut state, _) = test_state();
        let path = r"C:\资料";
        let mut legacy = ClipboardItem::new_text(0, "", ContentType::File, None, None);
        legacy.content_hash = 42;
        legacy.file_data = "legacy folder data".into();
        state.db.upsert(&legacy).unwrap();
        let id = state.db.get_by_hash(42).unwrap().unwrap().id;

        let mut folder = ClipboardItem::new_text(0, path, ContentType::PlainText, None, None);
        folder.content_hash = 42;
        folder.meta_type = "path".into();
        state.import_favorites(vec![folder]).unwrap();

        let saved = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(saved.content_type, ContentType::PlainText);
        assert_eq!(saved.full_text, path);
        assert_eq!(saved.meta_type, "path");
        assert!(saved.file_data.is_empty());
        assert!(saved.is_favorite);
    }

    #[test]
    fn merged_rich_filter_loads_both_plain_and_rich_content() {
        let (mut state, _) = test_state();
        for item in [
            ClipboardItem::new_text(0, "普通", ContentType::PlainText, None, None),
            ClipboardItem::new_text(0, "富文本", ContentType::RichText, None, None),
        ] {
            state.db.upsert(&item).unwrap();
        }
        state.filters.select_type(Some("rich_text"));
        state.reload_items();
        assert_eq!(state.items.len(), 2);
    }
    use crate::core::types::{ClipboardItem, ContentType, RichData};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    #[test]
    fn extracting_links_preserves_original_source_and_source_filter() {
        let (mut state, _) = test_state();
        state.settings.auto_fetch_url_title = false;
        let source = crate::core::types::SourceAppInfo {
            app_name: "Browser".into(),
            icon_base64: "original-source-icon".into(),
        };
        state.filters.set_source_app(Some(&source.app_name));
        let original = ClipboardItem::new_text(
            0,
            "分享 https://b23.tv/abc https://b23.tv/abc 和 https://example.com/test",
            ContentType::PlainText,
            Some(&source),
            None,
        );
        state.db.upsert(&original).unwrap();
        let stored = state
            .db
            .get_by_hash(original.content_hash)
            .unwrap()
            .unwrap();
        state.extract_item_links(stored.id);
        assert_eq!(state.items.len(), 3);
        assert_eq!(
            state.db.get_by_id(stored.id).unwrap().unwrap().full_text,
            original.full_text
        );
        let links: Vec<_> = state
            .items
            .iter()
            .filter(|item| item.meta_type == "link")
            .collect();
        assert_eq!(links.len(), 2);
        assert!(
            links
                .iter()
                .all(|item| item.source_app_name == source.app_name)
        );
        for link in &links {
            let saved = state.db.get_by_id(link.id).unwrap().unwrap();
            assert_eq!(saved.source_app_icon, source.icon_base64);
        }
        state.extract_item_links(stored.id);
        assert_eq!(state.items.len(), 3);
        assert_eq!(
            state.db.get_by_id(stored.id).unwrap().unwrap().full_text,
            original.full_text
        );
    }

    #[test]
    fn extracting_links_twice_at_history_limit_keeps_original() {
        let (mut state, _) = test_state();
        state.settings.auto_fetch_url_title = false;
        state.settings.max_items = 2;
        let original = ClipboardItem::new_text(
            0,
            "分享 https://example.com/test",
            ContentType::PlainText,
            None,
            None,
        );
        state.db.upsert(&original).unwrap();
        let stored = state
            .db
            .get_by_hash(original.content_hash)
            .unwrap()
            .unwrap();
        for _ in 0..2 {
            state.extract_item_links(stored.id);
            assert_eq!(state.items.len(), 2);
            let saved = state.db.get_by_id(stored.id).unwrap().unwrap();
            assert_eq!(saved.full_text, original.full_text);
            assert_eq!(saved.content_hash, original.content_hash);
            assert_eq!(saved.updated_at, stored.updated_at);
            assert_eq!(
                state
                    .items
                    .iter()
                    .filter(|item| item.meta_type == "link")
                    .count(),
                1
            );
        }
        // Even when the output cannot fit alongside its input, keep the original.
        state.settings.max_items = 1;
        state.extract_item_links(stored.id);
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].id, stored.id);
        assert_eq!(state.items[0].full_text, original.full_text);
    }

    #[test]
    fn extracting_links_deletes_source_only_when_both_settings_are_enabled() {
        for (detect, delete, text, should_delete) in [
            (
                true,
                true,
                "分享 https://example.com/one https://example.com/two",
                true,
            ),
            (true, false, "分享 https://example.com/one", false),
            (false, true, "分享 https://example.com/one", false),
            (true, true, "普通文本", false),
        ] {
            let (mut state, _) = test_state();
            state.settings.auto_fetch_url_title = false;
            state.settings.auto_detect_links = detect;
            state.settings.delete_source_after_link_extraction = delete;
            let original = ClipboardItem::new_text(0, text, ContentType::PlainText, None, None);
            state.db.upsert(&original).unwrap();
            let id = state
                .db
                .get_by_hash(original.content_hash)
                .unwrap()
                .unwrap()
                .id;
            state.extract_item_links(id);
            assert_eq!(state.db.get_by_id(id).unwrap().is_none(), should_delete);
            if should_delete {
                assert_eq!(state.items.len(), 2);
            }
        }
    }

    #[test]
    fn extracting_links_keeps_source_when_one_link_fails_to_insert() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("extraction.db");
        let (mut state, _) = test_state();
        state.db = Database::open(path.to_str().unwrap()).unwrap();
        state.settings.auto_fetch_url_title = false;
        state.settings.auto_detect_links = true;
        state.settings.delete_source_after_link_extraction = true;
        let original = ClipboardItem::new_text(
            0,
            "分享 https://example.com/one https://example.com/two",
            ContentType::PlainText,
            None,
            None,
        );
        state.db.upsert(&original).unwrap();
        let id = state
            .db
            .get_by_hash(original.content_hash)
            .unwrap()
            .unwrap()
            .id;
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TRIGGER fail_second_link BEFORE INSERT ON clipboard_items WHEN NEW.full_text = 'https://example.com/two' BEGIN SELECT RAISE(FAIL, 'injected failure'); END;").unwrap();
        state.extract_item_links(id);
        assert_eq!(
            state.db.get_by_id(id).unwrap().unwrap().full_text,
            original.full_text
        );
        assert_eq!(state.items.len(), 2);
        connection
            .execute_batch("DROP TRIGGER fail_second_link")
            .unwrap();
        state.extract_item_links(id);
        assert!(state.db.get_by_id(id).unwrap().is_none());
        assert_eq!(state.items.len(), 2);
    }

    #[test]
    fn type_filter_reorder_preserves_visibility_and_active_filter() {
        use crate::core::settings::TypeFilterEntry;
        let (mut state, _) = test_state();
        state.settings.type_filter_config = vec![
            TypeFilterEntry {
                key: "text".into(),
                visible: true,
            },
            TypeFilterEntry {
                key: "image".into(),
                visible: false,
            },
            TypeFilterEntry {
                key: "link".into(),
                visible: true,
            },
        ];
        state.filters.select_type(Some("text"));
        state.reorder_type_filter("text", "link", true);
        let entries = &state.settings.type_filter_config;
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.key.as_str())
                .collect::<Vec<_>>(),
            vec!["image", "link", "text"]
        );
        assert!(!entries[0].visible);
        assert!(entries[2].visible);
        assert!(state.filters.is_type_active(Some("text")));
        let saved = entries.clone();
        state.reorder_type_filter("missing", "text", false);
        assert_eq!(state.settings.type_filter_config, saved);
        let settings: AppSettings =
            toml::from_str(&toml::to_string(&state.settings).unwrap()).unwrap();
        assert_eq!(settings.type_filter_config, saved);
    }

    /// Insert a plain-text item with a controlled timestamp offset (seconds in
    /// the past) and return its real database id.
    ///
    /// `upsert` intentionally never writes `is_favorite` (captured items start
    /// as non-favorites), so favorite items are set via `toggle_favorite` and
    /// then re-upserted to restore the controlled `updated_at`.
    fn insert_item_at_age(
        state: &mut AppState,
        id: i64,
        is_favorite: bool,
        full_text: &str,
        age_secs: i64,
    ) -> i64 {
        let mut item = make_item(id, ContentType::PlainText, is_favorite, full_text);
        let ts = chrono::Utc::now() - chrono::Duration::seconds(age_secs);
        item.created_at = ts;
        item.updated_at = ts;
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        let real_id = state.db.get_by_hash(hash).unwrap().unwrap().id;
        if is_favorite {
            state.db.toggle_favorite(real_id).unwrap();
            state.db.upsert(&item).unwrap(); // restore updated_at, keep is_favorite
        }
        real_id
    }

    fn item_texts(state: &AppState) -> Vec<&str> {
        state.items.iter().map(|i| i.full_text.as_str()).collect()
    }
    #[test]
    fn favorites_sort_modes_keep_stable_manual_positions() {
        use crate::core::settings::FavoritesSort;
        let now = chrono::Utc::now();
        let mut alpha = make_item(1, ContentType::PlainText, true, "Alpha");
        let mut beta = make_item(2, ContentType::PlainText, true, "beta");
        let mut gamma = make_item(3, ContentType::PlainText, true, "Gamma");
        alpha.updated_at = now - chrono::Duration::seconds(2);
        beta.updated_at = now;
        gamma.updated_at = now - chrono::Duration::seconds(1);
        let order = vec![
            gamma.content_hash.to_string(),
            alpha.content_hash.to_string(),
            beta.content_hash.to_string(),
        ];
        let mut items = vec![beta, gamma, alpha];
        sort_favorites(&mut items, FavoritesSort::Name, &order);
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 2, 3]);
        sort_favorites(&mut items, FavoritesSort::Time, &order);
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [2, 3, 1]);
        sort_favorites(&mut items, FavoritesSort::Manual, &order);
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [3, 1, 2]);
        items[0].id = 99;
        sort_favorites(&mut items, FavoritesSort::Manual, &order);
        assert_eq!(
            items[0].id, 99,
            "manual order follows content, not database IDs"
        );
        assert!(crate::core::reorder::move_relative(&mut items, 0, 2, true));
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), [1, 2, 99]);
    }

    #[test]
    fn favorites_panel_never_inherits_nonfavorite_history() {
        let (mut state, _) = test_state();
        insert_item_at_age(&mut state, 1, false, "普通记录", 1);
        let favorite = insert_item_at_age(&mut state, 2, true, "已收藏记录", 2);
        state.filters.select_type(Some("image"));
        state.reload_quick_items();
        assert_eq!(
            state.quick_items().iter().map(|i| i.id).collect::<Vec<_>>(),
            vec![favorite]
        );
        state.reload_quick_items();
        assert!(state.quick_items().iter().all(|i| i.is_favorite));
    }

    /// Insert a path-type item; used with `filter_foreign_paths` tests.
    fn insert_path_item_at_age(
        state: &mut AppState,
        id: i64,
        full_path: &str,
        age_secs: i64,
    ) -> i64 {
        let mut item = make_item(id, ContentType::PlainText, false, full_path);
        item.meta_type = "path".to_string();
        let ts = chrono::Utc::now() - chrono::Duration::seconds(age_secs);
        item.created_at = ts;
        item.updated_at = ts;
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        state.db.get_by_hash(hash).unwrap().unwrap().id
    }

    #[test]
    fn keyword_search_skips_non_matching_pages_when_disabled() {
        let (mut state, _dirty) = test_state();
        // The first 128 candidates (one full page) contain no match; the match
        // sits on the next page. An empty filtered page must not end the scan.
        for i in 0..128 {
            insert_item_at_age(&mut state, 1000 + i, false, "filler", 1 + i);
        }
        insert_item_at_age(&mut state, 2000, false, "needle late", 1000);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(item_texts(&state), vec!["needle late"]);
    }

    #[test]
    fn keyword_search_skips_non_matching_pages_when_enabled() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        // Same one-page gap; the later favorite and regular matches must both
        // be found and grouped correctly.
        for i in 0..128 {
            insert_item_at_age(&mut state, 1000 + i, false, "filler", 1 + i);
        }
        let fav_id = insert_item_at_age(&mut state, 2000, true, "needle fav late", 1000);
        insert_item_at_age(&mut state, 2001, false, "needle reg late", 1001);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(state.items.len(), 2);
        assert_eq!(state.items[0].id, fav_id);
        assert!(state.items[0].is_favorite);
        assert!(!state.items[1].is_favorite);
    }

    #[test]
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    fn keyword_search_continues_after_fully_filtered_foreign_path_page() {
        let (mut state, _dirty) = test_state();
        state.settings.filter_foreign_paths = true;
        // One full page of foreign paths is filtered out entirely; the scan
        // must continue to the native path match on the next page.
        // The foreign path is chosen per platform: Unix absolute paths are
        // foreign on Windows, Windows-style paths are foreign on macOS.
        // Linux is excluded because its path_is_native() stub accepts all
        // paths, so the path filter can never remove a page there.
        #[cfg(target_os = "windows")]
        let foreign_path = "/usr/share/lib/file.txt";
        #[cfg(target_os = "macos")]
        let foreign_path = "C:\\share\\lib\\file.txt";
        #[cfg(target_os = "windows")]
        let native_path = "C:\\needle\\file.txt";
        #[cfg(target_os = "macos")]
        let native_path = "/Users/needle/file.txt";

        for i in 0..128 {
            insert_path_item_at_age(&mut state, 1000 + i, foreign_path, 1 + i);
        }
        insert_path_item_at_age(&mut state, 2000, native_path, 1000);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(item_texts(&state), vec![native_path]);
    }

    #[test]
    fn keyword_search_keeps_time_order_when_favorites_first_disabled() {
        let (mut state, _dirty) = test_state();
        insert_item_at_age(&mut state, 1, false, "needle reg-new", 1);
        insert_item_at_age(&mut state, 2, false, "needle reg-mid", 2);
        insert_item_at_age(&mut state, 3, true, "needle fav-old", 3);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(
            item_texts(&state),
            vec!["needle reg-new", "needle reg-mid", "needle fav-old"]
        );
    }

    #[test]
    fn keyword_search_prioritizes_favorites_when_enabled() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        insert_item_at_age(&mut state, 1, false, "needle reg-new", 1);
        insert_item_at_age(&mut state, 2, false, "needle reg-mid", 2);
        insert_item_at_age(&mut state, 3, true, "needle fav-old", 3);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(
            item_texts(&state),
            vec!["needle fav-old", "needle reg-new", "needle reg-mid"]
        );
    }

    #[test]
    fn keyword_search_keeps_time_order_within_groups() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        insert_item_at_age(&mut state, 1, true, "needle fav-newer", 1);
        insert_item_at_age(&mut state, 2, false, "needle reg-newer", 2);
        insert_item_at_age(&mut state, 3, true, "needle fav-older", 3);
        insert_item_at_age(&mut state, 4, false, "needle reg-older", 4);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(
            item_texts(&state),
            vec![
                "needle fav-newer",
                "needle fav-older",
                "needle reg-newer",
                "needle reg-older"
            ]
        );
    }

    #[test]
    fn keyword_search_groups_respect_sort_by_created() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        state.settings.sort_by_created = true;
        insert_item_at_age(&mut state, 1, false, "needle reg-newer", 1);
        insert_item_at_age(&mut state, 2, true, "needle fav-newer", 2);
        insert_item_at_age(&mut state, 3, false, "needle reg-older", 3);
        insert_item_at_age(&mut state, 4, true, "needle fav-older", 4);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(
            item_texts(&state),
            vec![
                "needle fav-newer",
                "needle fav-older",
                "needle reg-newer",
                "needle reg-older"
            ]
        );
    }

    #[test]
    fn favorites_first_does_not_reorder_main_list_without_keyword() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        insert_item_at_age(&mut state, 1, false, "alpha", 1);
        insert_item_at_age(&mut state, 2, true, "beta", 2);
        insert_item_at_age(&mut state, 3, false, "gamma", 3);

        state.reload_items();

        assert_eq!(item_texts(&state), vec!["alpha", "beta", "gamma"]);
    }

    #[test]
    fn favorites_first_with_favorites_only_filter_matches_existing_behavior() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        insert_item_at_age(&mut state, 1, false, "needle reg", 1);
        insert_item_at_age(&mut state, 2, true, "needle fav-a", 2);
        insert_item_at_age(&mut state, 3, true, "needle fav-b", 3);

        state.filters.set_keyword("needle");
        state.filters.toggle_favorites_only();
        state.reload_items();

        assert_eq!(item_texts(&state), vec!["needle fav-a", "needle fav-b"]);
    }

    #[test]
    fn favorites_beyond_old_stop_point_still_enter_results_when_enabled() {
        let (mut state, _dirty) = test_state();
        state.settings.max_items = 0;
        state.settings.search_favorites_first = true;
        // The first 201 scanned candidates are regular matches. The
        // favorites still fall inside the search scan limit.
        for i in 0..201 {
            insert_item_at_age(&mut state, 1000 + i, false, "needle", 10 + i);
        }
        insert_item_at_age(&mut state, 3000, true, "needle fav-old-a", 1000);
        insert_item_at_age(&mut state, 3001, true, "needle fav-old-b", 1001);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(state.items.len(), 200);
        assert!(state.items[0].is_favorite);
        assert!(state.items[1].is_favorite);
        assert_eq!(state.items[0].full_text, "needle fav-old-a");
        assert_eq!(state.items[1].full_text, "needle fav-old-b");
        assert!(!state.items[2].is_favorite);
    }

    #[test]
    fn favorites_beyond_stop_point_not_found_when_disabled() {
        let (mut state, _dirty) = test_state();
        state.settings.max_items = 0;
        for i in 0..201 {
            insert_item_at_age(&mut state, 1000 + i, false, "needle", 10 + i);
        }
        insert_item_at_age(&mut state, 3000, true, "needle fav-old", 1000);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(state.items.len(), 200);
        assert!(state.items.iter().all(|i| !i.is_favorite));
    }

    #[test]
    fn favorite_bucket_fill_ends_scan_early_and_caps_result() {
        let (mut state, _dirty) = test_state();
        state.settings.max_items = 0;
        state.settings.search_favorites_first = true;
        for i in 0..201 {
            insert_item_at_age(&mut state, 1000 + i, true, "needle", 10 + i);
        }
        insert_item_at_age(&mut state, 3000, false, "needle reg", 1000);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(state.items.len(), 200);
        assert!(state.items.iter().all(|i| i.is_favorite));
    }

    #[test]
    fn toggling_favorite_during_search_reorders_results() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        insert_item_at_age(&mut state, 1, false, "needle reg", 1);
        let fav_id = insert_item_at_age(&mut state, 2, true, "needle fav", 2);
        let reg_id = insert_item_at_age(&mut state, 3, false, "needle other", 3);

        state.filters.set_keyword("needle");
        state.reload_items();
        assert_eq!(state.items[0].id, fav_id);

        // Full refresh must move the toggled item into the favorite group.
        state.toggle_favorite(reg_id);
        assert_eq!(state.items[0].id, reg_id);
        assert!(state.items[0].is_favorite);
        assert_eq!(state.items[1].id, fav_id);
    }

    #[test]
    fn toggling_favorite_without_keyword_keeps_incremental_update() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        insert_item_at_age(&mut state, 1, false, "alpha", 1);
        let beta_id = insert_item_at_age(&mut state, 2, false, "beta", 2);
        insert_item_at_age(&mut state, 3, true, "gamma", 3);

        state.reload_items();
        assert_eq!(state.items[0].full_text, "alpha");

        // No keyword: incremental path keeps the list order in place.
        state.toggle_favorite(beta_id);
        assert_eq!(state.items[0].full_text, "alpha");
        assert!(state.items[1].is_favorite);
    }

    #[test]
    fn batch_toggling_favorites_during_search_reorders_results() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        let reg_a = insert_item_at_age(&mut state, 1, false, "needle a", 1);
        let reg_b = insert_item_at_age(&mut state, 2, false, "needle b", 2);
        let fav_id = insert_item_at_age(&mut state, 3, true, "needle fav", 3);
        let reg_c = insert_item_at_age(&mut state, 4, false, "needle c", 4);

        state.filters.set_keyword("needle");
        state.reload_items();
        assert_eq!(state.items[0].id, fav_id);

        state.selected_ids = vec![reg_a, reg_b];
        state.batch_toggle_favorite();

        // Both toggled items join the favorite group; the untouched favorite
        // stays there and the non-favorite stays at the end.
        assert_eq!(state.items.len(), 4);
        assert!(state.items[0].is_favorite);
        assert!(state.items[1].is_favorite);
        assert!(state.items[2].is_favorite);
        assert_eq!(state.items[2].id, fav_id);
        assert_eq!(state.items[3].id, reg_c);
        assert!(!state.items[3].is_favorite);
        assert!(state.selected_ids.is_empty());
    }

    #[test]
    fn range_select_replaces_the_entire_selection() {
        let (mut state, _dirty) = test_state();
        state.selected_ids = vec![1, 2, 3];
        // Ctrl/Cmd+A select-all hands the full visible id set to range_select,
        // which must replace (not merge) any prior selection wholesale.
        state.range_select(&[10, 20, 30, 40]);
        assert_eq!(state.selected_ids, vec![10, 20, 30, 40]);
    }

    #[test]
    fn favorites_beyond_scan_limit_are_not_found() {
        let (mut state, _dirty) = test_state();
        state.settings.max_items = 0;
        state.settings.search_favorites_first = true;
        // With a configured limit of 200, the scan covers 200 × 8 = 1600 rows;
        // the favorite below sits outside that window and must not appear.
        for i in 0..1601 {
            insert_item_at_age(&mut state, 2000 + i, false, "needle", 10 + i);
        }
        insert_item_at_age(&mut state, 3000, true, "needle fav-beyond", 5000);

        state.filters.set_keyword("needle");
        state.reload_items();

        assert_eq!(state.items.len(), 200);
        assert!(state.items.iter().all(|i| !i.is_favorite));
    }

    #[test]
    fn item_hotkey_update_is_local_metadata_only() {
        let (mut state, dirty) = test_state();
        dirty.store(false, Ordering::SeqCst);

        let mut item = make_item(1, ContentType::PlainText, true, "hello");
        item.created_at = chrono::Utc::now() - chrono::Duration::days(1);
        item.updated_at = item.created_at;
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        let db_item = state.db.get_by_hash(hash).unwrap().unwrap();
        let item_id = db_item.id;
        state.items.push(db_item.clone());

        let before_updated_at = db_item.updated_at;
        let format =
            serde_json::to_string(&crate::core::types::HotkeyPasteFormat::PlainText).unwrap();
        state.update_item_hotkey(item_id, "Ctrl+Alt+1", &format);

        let after_set = state.db.get_by_id(item_id).unwrap().unwrap();
        assert_eq!(after_set.updated_at, before_updated_at);
        assert_eq!(after_set.custom_hotkey, "Ctrl+Alt+1");
        assert_eq!(
            state.get_item_hotkey_format(item_id),
            crate::core::types::HotkeyPasteFormat::PlainText
        );
        assert!(!dirty.load(Ordering::SeqCst));

        state.clear_item_hotkey(item_id);
        let after_clear = state.db.get_by_id(item_id).unwrap().unwrap();
        assert_eq!(after_clear.updated_at, before_updated_at);
        assert!(after_clear.custom_hotkey.is_empty());
        assert!(!dirty.load(Ordering::SeqCst));
    }

    #[test]
    fn item_hotkey_format_accepts_legacy_variant_names() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(1, ContentType::PlainText, false, "hello");
        item.custom_hotkey_format = "Hex".to_string();
        state.items.push(item);

        assert_eq!(
            state.get_item_hotkey_format(1),
            crate::core::types::HotkeyPasteFormat::Hex
        );
    }

    // ── should_mark_sync_dirty ──────────────────────────────────────

    #[test]
    fn dirty_image_type_false_when_image_sync_disabled() {
        let (state, _dirty) = test_state();
        let item = make_item(1, ContentType::Image, false, "img.png");
        assert!(!state.should_mark_sync_dirty(&item));
    }

    #[test]
    fn source_filter_reset_on_show_is_optional_and_preserves_other_filters() {
        let (mut state, _) = test_state();
        state.filters.set_source_app(Some("Browser"));
        state.filters.toggle_favorites_only();
        state.filters.set_keyword("hello");
        assert!(!state.reset_source_filter_for_show());
        assert!(state.filters.is_source_app_active("Browser"));
        state.settings.reset_source_filter_on_show = true;
        assert!(state.reset_source_filter_for_show());
        assert!(!state.filters.has_source_app_filter());
        assert!(state.filters.is_favorites_active());
        assert_eq!(state.filters.keyword_terms(), ["hello"]);
    }

    #[test]
    fn source_apps_sort_by_total_count_independent_of_active_filter() {
        let (mut state, _) = test_state();
        state.settings.show_source_app = true;
        state.settings.source_app_filter_enabled = true;
        for (id, app) in [
            (1, "Editor"),
            (2, "Browser"),
            (3, "Editor"),
            (4, "Terminal"),
            (5, "Terminal"),
            (6, " "),
        ] {
            let mut item = make_item(id, ContentType::PlainText, false, &format!("clip-{id}"));
            item.source_app_name = app.into();
            state.db.upsert(&item).unwrap();
        }
        state.set_source_app_filter(Some("Browser"));
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.source_app_names, ["Editor", "Terminal", "Browser"]);
        let mut item = make_item(7, ContentType::PlainText, false, "another-terminal-item");
        item.source_app_name = "Terminal".into();
        state.db.upsert(&item).unwrap();
        state.reload_items();
        assert_eq!(state.source_app_names, ["Terminal", "Editor", "Browser"]);
    }

    #[test]
    fn source_app_filter_is_single_select_and_preserves_all_choices() {
        let (mut state, _) = test_state();
        state.settings.show_source_app = true;
        state.settings.source_app_filter_enabled = true;
        for (id, app, favorite) in [
            (1, "O'Reilly", true),
            (2, "Browser", false),
            (3, "Editor", true),
            (4, "", true),
        ] {
            let mut item = make_item(id, ContentType::PlainText, favorite, &format!("clip-{id}"));
            item.source_app_name = app.into();
            state.db.upsert(&item).unwrap();
            if favorite {
                let saved = state.db.get_by_hash(item.content_hash).unwrap().unwrap();
                state.db.set_favorite(saved.id, true).unwrap();
            }
        }
        state.set_source_app_filter(Some("O'Reilly"));
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.source_app_names, ["Browser", "Editor", "O'Reilly"]);
        state.set_source_app_filter(Some("Browser"));
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].source_app_name, "Browser");
        assert!(!state.filters.is_source_app_active("O'Reilly"));
        state.set_source_app_filter(Some("Browser"));
        assert_eq!(state.items.len(), 1);
        assert!(state.filters.is_source_app_active("Browser"));
        state.filters.toggle_favorites_only();
        state.reload_items();
        assert!(state.items.is_empty());
        state.set_source_app_filter(Some("O'Reilly"));
        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].source_app_name, "O'Reilly");
        state.set_source_app_filter(None);
        assert_eq!(state.items.len(), 3);
        assert!(state.filters.is_favorites_active());
    }

    #[test]
    fn dirty_image_type_true_when_image_sync_enabled() {
        let (mut state, _dirty) = test_state();
        state.settings.sync_include_images = true;
        state.settings.sync_favorites_only = false;
        let item = make_item(1, ContentType::Image, false, "img.png");
        assert!(state.should_mark_sync_dirty(&item));
    }

    #[test]
    fn dirty_file_type_always_false() {
        let (state, _dirty) = test_state();
        let item = make_item(1, ContentType::File, false, "doc.pdf");
        assert!(!state.should_mark_sync_dirty(&item));
    }

    #[test]
    fn transfer_backing_records_are_visible_only_in_transfer_view() {
        let (mut state, _dirty) = test_state();
        let ordinary = make_item(1, ContentType::File, false, "report.pdf");
        let mut backing = make_item(2, ContentType::File, false, "report.pdf");
        backing.meta_type = "transfer".into();
        backing.file_data = FileData {
            files: vec![crate::core::types::FileInfo {
                name: "report.pdf".into(),
                path: "C:\\cache\\report.pdf".into(),
                is_dir: false,
            }],
            transfer: true,
            remote_hash: "a".repeat(64),
        }
        .to_json();
        state.items = vec![ordinary.clone(), backing];

        let visible = state.visible_items();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].id, ordinary.id);

        state.transfer_filter_active = true;
        state.transfer_entries = vec![crate::core::transfer_types::ResolvedEntry {
            entry: crate::core::transfer_types::ManifestEntry {
                hash: "a".repeat(64),
                blob_id: String::new(),
                name: "report.pdf".into(),
                ext: "pdf".into(),
                size: 42,
                uploaded_at: chrono::Utc::now().to_rfc3339(),
                expires_at: String::new(),
                uploaded_by: "test".into(),
                pinned: false,
            },
            is_local: true,
            local_path: Some("C:\\cache\\report.pdf".into()),
        }];

        let visible = state.visible_items();
        assert_eq!(visible.len(), 1);
        assert!(visible[0].id < 0);
        assert!(FileData::from_json(&visible[0].file_data).is_transfer());

        state.select_type_filter(Some("file"));
        let visible_after_db_filter = state.visible_items();
        assert_eq!(visible_after_db_filter.len(), 1);
        assert!(visible_after_db_filter[0].id < 0);
    }

    /// Opening an entry externally hands over what the edit panel edits: the
    /// HTML document for HTML entries, the text itself for everything else.
    #[test]
    fn opening_a_text_entry_externally_uses_the_document_not_the_visible_text() {
        let mut html = make_item(1, ContentType::RichText, false, "hello");
        html.meta_type = "html".to_string();
        html.rich_data = RichData {
            html: Some("<p>hello</p>".into()),
            ..Default::default()
        }
        .to_json();
        assert_eq!(editor_text(&html), "<p>hello</p>");

        // Without a stored document the visible text is all there is.
        let mut bare = make_item(2, ContentType::RichText, false, "hi");
        bare.meta_type = "html".to_string();
        assert_eq!(editor_text(&bare), "hi");

        let plain = make_item(3, ContentType::PlainText, false, "just text");
        assert_eq!(editor_text(&plain), "just text");

        let mut markdown = make_item(4, ContentType::PlainText, false, "# Title");
        markdown.meta_type = "markdown".to_string();
        assert_eq!(editor_text(&markdown), "# Title");
    }

    /// Seed an entry, mirror it to a file the way `open_item_in_editor` does,
    /// and hand back the mirror path and the row's id.
    fn mirror_entry(state: &mut AppState, item: ClipboardItem) -> (i64, std::path::PathBuf) {
        state.db.upsert(&item).unwrap();
        let id = state.db.get_by_hash(item.content_hash).unwrap().unwrap().id;
        state.reload_items();
        let stored = state.db.get_by_id(id).unwrap().unwrap();
        let path = state
            .mirror_for_external_editor(&stored, &editor_text(&stored))
            .expect("mirror file written");
        (id, path)
    }

    /// What the user saves in an external editor lands back in the entry.
    #[test]
    fn an_external_editor_save_is_read_back_into_the_entry() {
        let (mut state, dirty) = test_state();
        let (id, path) = mirror_entry(
            &mut state,
            make_item(1, ContentType::PlainText, false, "before"),
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before");
        // Favorites are the default sync scope, so this edit has to mark the
        // data dirty: an external save syncs onward like any other edit.
        state.db.set_favorite(id, true).unwrap();
        state.reload_items();

        // Saving in the external editor changes the file; the poll applies it.
        std::fs::write(&path, "after the external edit").unwrap();
        assert!(state.poll_external_editor_edits());

        let stored = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(stored.full_text, "after the external edit");
        assert!(state.toast_message.is_some(), "the sync is reported");
        assert!(dirty.load(Ordering::SeqCst), "the edit is synced onward");
        // The in-memory list the cards render from was updated too.
        assert_eq!(
            state.items.iter().find(|it| it.id == id).unwrap().full_text,
            "after the external edit"
        );

        // Nothing further saved: the next poll has nothing to do.
        assert!(!state.poll_external_editor_edits());
        assert_eq!(state.external_editor_targets.len(), 1);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn external_edit_marks_a_favorite_dirty_even_when_it_is_not_loaded() {
        let (mut state, dirty) = test_state();
        let (id, path) = mirror_entry(
            &mut state,
            make_item(11, ContentType::PlainText, true, "hidden favorite"),
        );
        state.db.set_favorite(id, true).unwrap();
        state.items.clear();
        // The replacement must differ in *length* as well as content: an
        // external save is detected by (len, mtime), and two same-length writes
        // inside one system clock tick share a timestamp.
        std::fs::write(&path, "edited favorite text").unwrap();

        assert!(state.poll_external_editor_edits());
        assert_eq!(
            state.db.get_by_id(id).unwrap().unwrap().full_text,
            "edited favorite text"
        );
        assert!(dirty.load(Ordering::SeqCst));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn external_edit_does_not_overwrite_a_newer_in_app_edit() {
        let (mut state, _dirty) = test_state();
        let (id, path) = mirror_entry(
            &mut state,
            make_item(12, ContentType::PlainText, false, "original"),
        );
        assert!(state.save_edited_item(id, "newer in app", "plain_text"));
        std::fs::write(&path, "stale external save").unwrap();

        assert!(!state.poll_external_editor_edits());
        assert_eq!(
            state.db.get_by_id(id).unwrap().unwrap().full_text,
            "newer in app"
        );
        assert!(state.external_editor_targets.is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn atomic_external_save_is_seen_after_a_temporary_missing_file() {
        let (mut state, _dirty) = test_state();
        let (id, path) = mirror_entry(
            &mut state,
            make_item(13, ContentType::PlainText, false, "before rename"),
        );
        std::fs::remove_file(&path).unwrap();
        assert!(!state.poll_external_editor_edits());
        assert_eq!(state.external_editor_targets.len(), 1);

        std::fs::write(&path, "after rename").unwrap();
        assert!(state.poll_external_editor_edits());
        assert_eq!(
            state.db.get_by_id(id).unwrap().unwrap().full_text,
            "after rename"
        );
        let _ = std::fs::remove_file(&path);
    }

    /// An HTML entry's mirror holds the document, and the edit comes back as a
    /// document under the same type.
    #[test]
    fn an_external_edit_of_an_html_entry_round_trips_the_document() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(2, ContentType::RichText, false, "hello");
        item.meta_type = "html".to_string();
        item.rich_data = RichData {
            html: Some("<p>hello</p>".into()),
            ..Default::default()
        }
        .to_json();
        let (id, path) = mirror_entry(&mut state, item);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "<p>hello</p>");
        assert_eq!(
            path.extension().and_then(|e| e.to_str()),
            Some("html"),
            "an HTML entry goes out as a document, so the shell picks an app              that can open one"
        );

        std::fs::write(&path, "<p>edited outside</p>").unwrap();
        assert!(state.poll_external_editor_edits());

        let stored = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(
            RichData::from_json(&stored.rich_data).html.as_deref(),
            Some("<p>edited outside</p>")
        );
        assert_eq!(stored.meta_type, "html", "the entry keeps its type");
        let _ = std::fs::remove_file(&path);
    }

    /// The mirror's extension follows the entry's format: the shell decides
    /// which application opens the file from it.
    #[test]
    fn the_mirror_extension_follows_the_entry_format() {
        assert_eq!(editor_file_extension("plain_text"), "txt");
        assert_eq!(editor_file_extension("color"), "txt");
        assert_eq!(editor_file_extension("secret"), "txt");
        assert_eq!(editor_file_extension("markdown"), "md");
        assert_eq!(editor_file_extension("html"), "html");

        let (mut state, _dirty) = test_state();
        let mut markdown = make_item(5, ContentType::PlainText, false, "# Title");
        markdown.meta_type = "markdown".to_string();
        let (_, path) = mirror_entry(&mut state, markdown);
        assert_eq!(path.extension().and_then(|e| e.to_str()), Some("md"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "# Title");
        let _ = std::fs::remove_file(&path);
    }

    /// Deleting the entry while its mirror is open stops the watch — the next
    /// save in that editor is not resurrected as a new entry.
    #[test]
    fn an_external_edit_of_a_deleted_entry_is_dropped() {
        let (mut state, _dirty) = test_state();
        let (id, path) = mirror_entry(
            &mut state,
            make_item(3, ContentType::PlainText, false, "gone soon"),
        );

        state.db.delete_item(id).unwrap();
        state.reload_items();
        std::fs::write(&path, "typed into a deleted entry").unwrap();

        assert!(!state.poll_external_editor_edits());
        assert!(state.external_editor_targets.is_empty());
        assert!(state.db.get_by_id(id).unwrap().is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn deleting_local_db_file_changes_transfer_entry_to_cloud_only() {
        let (mut state, _dirty) = test_state();
        let directory = std::env::temp_dir().join(format!(
            "clippi-delete-local-transfer-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("download.bin");
        std::fs::write(&path, b"downloaded").unwrap();
        let path_text = path.to_string_lossy().into_owned();
        let remote_hash = "f".repeat(64);

        let mut local_item = make_item(0, ContentType::File, false, "download.bin");
        local_item.content_hash = 0x1010;
        local_item.file_data = FileData {
            files: vec![crate::core::types::FileInfo {
                name: "download.bin".into(),
                path: path_text.clone(),
                is_dir: false,
            }],
            transfer: false,
            remote_hash: remote_hash.clone(),
        }
        .to_json();
        state.db.upsert(&local_item).unwrap();
        let local_item = state.db.get_by_hash(0x1010).unwrap().unwrap();

        let mut backing_item = local_item.clone();
        backing_item.id = 0;
        backing_item.content_hash = 0x2020;
        backing_item.meta_type = "transfer".into();
        backing_item.file_data = FileData {
            files: vec![crate::core::types::FileInfo {
                name: "download.bin".into(),
                path: path_text.clone(),
                is_dir: false,
            }],
            transfer: true,
            remote_hash: remote_hash.clone(),
        }
        .to_json();
        state.db.upsert(&backing_item).unwrap();
        state.items.push(local_item.clone());
        state.transfer_entries = vec![crate::core::transfer_types::ResolvedEntry {
            entry: crate::core::transfer_types::ManifestEntry {
                hash: remote_hash,
                blob_id: String::new(),
                name: "download.bin".into(),
                ext: "bin".into(),
                size: 10,
                uploaded_at: chrono::Utc::now().to_rfc3339(),
                expires_at: String::new(),
                uploaded_by: "test".into(),
                pinned: false,
            },
            is_local: true,
            local_path: Some(path_text),
        }];

        state.delete_item(local_item.id);

        assert!(path.is_file());
        assert!(state.db.get_transfer_items().unwrap().is_empty());
        assert!(!state.transfer_entries[0].is_local);
        assert!(state.transfer_entries[0].local_path.is_none());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn leaving_transfer_view_cancels_queued_automatic_reads_only() {
        let (mut state, _dirty) = test_state();
        state.transfer_filter_active = true;
        state
            .pending_transfer_commands
            .push_back(crate::services::transfer_station::TransferCommand::Refresh);
        state
            .pending_transfer_commands
            .push_back(crate::services::transfer_station::TransferCommand::Cleanup);
        state.pending_transfer_commands.push_back(
            crate::services::transfer_station::TransferCommand::Upload {
                source_path: "pending.bin".into(),
                file_name: "pending.bin".into(),
            },
        );

        state.toggle_transfer_filter();

        assert!(!state.transfer_filter_active);
        assert!(!state.transfer_refreshing);
        assert_eq!(state.pending_transfer_commands.len(), 2);
        assert!(
            state
                .pending_transfer_commands
                .iter()
                .any(|command| matches!(
                    command,
                    crate::services::transfer_station::TransferCommand::Cleanup
                ))
        );
        assert!(matches!(
            state.pending_transfer_commands.back(),
            Some(crate::services::transfer_station::TransferCommand::Upload { .. })
        ));
    }

    #[test]
    fn toggle_transfer_refuses_without_enabled_backend() {
        // Enabled station but no sync backend at all: activation must fail,
        // show the toast, and leave the view state untouched so callers do
        // not switch pages or record a return view.
        let (mut state, _dirty) = test_state();
        state.settings.transfer_station_enabled = true;

        assert!(!state.toggle_transfer_filter());
        assert!(!state.transfer_filter_active);
        assert!(!state.transfer_refreshing);
        assert!(state.toast_message.is_some());
        assert!(state.pending_transfer_commands.is_empty());
    }

    #[test]
    fn toggle_transfer_refuses_when_selected_backend_disabled_or_deleted() {
        let (mut state, _dirty) = test_state();
        state.settings.transfer_station_enabled = true;
        state.settings.transfer_backend_id = "selected-id".to_string();
        state.settings.sync_backends = vec![backend_config("selected-id", true)];
        // The selected backend is disabled: no other backend may take over.
        state.settings.sync_backends[0].enabled = false;
        assert!(!state.toggle_transfer_filter());
        assert!(!state.transfer_filter_active);

        // The selected backend was deleted entirely.
        state.settings.sync_backends = vec![backend_config("other-id", true)];
        assert!(!state.toggle_transfer_filter());
        assert!(!state.transfer_filter_active);
    }

    #[test]
    fn toggle_transfer_activates_with_enabled_backend_and_reports_success() {
        let (mut state, _dirty) = test_state();
        state.settings.transfer_station_enabled = true;
        state.settings.sync_backends = vec![backend_config("backend-1", true)];

        assert!(state.toggle_transfer_filter());
        assert!(state.transfer_filter_active);
        assert!(state.transfer_refreshing);
        assert!(state.pending_transfer_commands.iter().any(|command| {
            matches!(
                command,
                crate::services::transfer_station::TransferCommand::Refresh
            )
        }));

        // Deactivating again always succeeds and reports success.
        assert!(state.toggle_transfer_filter());
        assert!(!state.transfer_filter_active);
    }

    #[test]
    fn toggle_transfer_keeps_station_off_when_station_disabled() {
        let (mut state, _dirty) = test_state();
        state.settings.transfer_station_enabled = false;
        state.settings.sync_backends = vec![backend_config("backend-1", true)];

        assert!(!state.toggle_transfer_filter());
        assert!(!state.transfer_filter_active);
        assert!(state.toast_message.is_some());
    }

    #[test]
    fn daily_transfer_cleanup_is_deduplicated() {
        let (mut state, _dirty) = test_state();

        state.queue_daily_transfer_cleanup();
        state.queue_daily_transfer_cleanup();

        assert_eq!(state.pending_transfer_commands.len(), 1);
        assert!(matches!(
            state.pending_transfer_commands.front(),
            Some(crate::services::transfer_station::TransferCommand::Cleanup)
        ));
    }

    #[test]
    fn transfer_batch_delete_queues_only_existing_entries() {
        let (mut state, _dirty) = test_state();
        let first_hash = "c".repeat(64);
        let second_hash = "d".repeat(64);
        state.transfer_entries = [first_hash.clone(), second_hash.clone()]
            .into_iter()
            .map(|hash| crate::core::transfer_types::ResolvedEntry {
                entry: crate::core::transfer_types::ManifestEntry {
                    hash,
                    blob_id: String::new(),
                    name: "file.bin".into(),
                    ext: "bin".into(),
                    size: 42,
                    uploaded_at: chrono::Utc::now().to_rfc3339(),
                    expires_at: String::new(),
                    uploaded_by: "test".into(),
                    pinned: false,
                },
                is_local: false,
                local_path: None,
            })
            .collect();

        state.delete_transfer_entries(&[first_hash, "e".repeat(64), second_hash]);

        assert_eq!(state.pending_transfer_commands.len(), 2);
        assert!(
            state
                .pending_transfer_commands
                .iter()
                .all(|command| matches!(
                    command,
                    crate::services::transfer_station::TransferCommand::Delete { .. }
                ))
        );
    }

    #[test]
    fn transfer_search_filters_manifest_names_with_shared_rules() {
        let (mut state, _dirty) = test_state();
        state.transfer_filter_active = true;
        let mut entries = Vec::new();
        for (hash_byte, name) in [('a', "Railway-Order.pdf"), ('b', "工作计划.docx")] {
            entries.push(crate::core::transfer_types::ResolvedEntry {
                entry: crate::core::transfer_types::ManifestEntry {
                    hash: hash_byte.to_string().repeat(64),
                    blob_id: String::new(),
                    name: name.into(),
                    ext: "bin".into(),
                    size: 42,
                    uploaded_at: chrono::Utc::now().to_rfc3339(),
                    expires_at: String::new(),
                    uploaded_by: "DESKTOP-A".into(),
                    pinned: false,
                },
                is_local: false,
                local_path: None,
            });
        }
        state.transfer_entries = entries;

        state.set_keyword("rail order");
        let visible = state.visible_items();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].full_text, "Railway-Order.pdf");

        state.set_keyword("gzjh");
        let visible = state.visible_items();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].full_text, "工作计划.docx");

        // Only the file name is searched — upload device must not match.
        state.set_keyword("DESKTOP-A");
        assert!(state.visible_items().is_empty());

        state.set_keyword("");
        assert_eq!(state.visible_items().len(), 2);
    }

    #[test]
    fn transfer_keyword_input_does_not_reload_database_items() {
        let (mut state, _dirty) = test_state();
        // Seed the DB and populate self.items through a normal reload.
        let item = make_item(1, ContentType::PlainText, false, "数据库条目");
        state.db.upsert(&item).unwrap();
        state.reload_items();
        let ids_before: Vec<i64> = state.items.iter().map(|item| item.id).collect();
        assert!(!ids_before.is_empty());

        state.transfer_filter_active = true;
        state.transfer_entries = vec![crate::core::transfer_types::ResolvedEntry {
            entry: crate::core::transfer_types::ManifestEntry {
                hash: "a".repeat(64),
                blob_id: String::new(),
                name: "计划.txt".into(),
                ext: "txt".into(),
                size: 1,
                uploaded_at: chrono::Utc::now().to_rfc3339(),
                expires_at: String::new(),
                uploaded_by: "test".into(),
                pinned: false,
            },
            is_local: false,
            local_path: None,
        }];

        // Keystrokes in the transfer view must not touch the DB-backed list.
        state.set_keyword("计划");
        assert_eq!(
            state.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            ids_before
        );
        let visible = state.visible_items();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].full_text, "计划.txt");

        state.set_keyword("");
        assert_eq!(
            state.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            ids_before
        );
    }

    #[test]
    fn transfer_pin_commands_are_deduplicated_and_reject_missing_entries() {
        let (mut state, _dirty) = test_state();
        state.transfer_filter_active = true;
        let hash = "a".repeat(64);
        state.transfer_entries = vec![crate::core::transfer_types::ResolvedEntry {
            entry: crate::core::transfer_types::ManifestEntry {
                hash: hash.clone(),
                blob_id: String::new(),
                name: "pin.bin".into(),
                ext: "bin".into(),
                size: 1,
                uploaded_at: chrono::Utc::now().to_rfc3339(),
                expires_at: String::new(),
                uploaded_by: "test".into(),
                pinned: false,
            },
            is_local: false,
            local_path: None,
        }];

        state.set_transfer_entry_pinned(&hash, true);
        state.set_transfer_entry_pinned(&hash, false);
        assert_eq!(state.pending_transfer_commands.len(), 1);
        assert!(state.pending_transfer_pin_updates.contains(&hash));
        assert!(matches!(
            state.pending_transfer_commands.front(),
            Some(
                crate::services::transfer_station::TransferCommand::SetPinned { pinned: true, .. }
            )
        ));

        state.set_transfer_entry_pinned("e".repeat(64).as_str(), true);
        assert_eq!(state.pending_transfer_commands.len(), 1);
        assert_eq!(
            state.toast_message,
            Some(I18nKey::TransferEntryExpired.text().into())
        );
    }

    #[test]
    fn dirty_favorites_only_non_fav_false() {
        let (mut state, _dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, false, "hello");
        assert!(!state.should_mark_sync_dirty(&item));
    }

    #[test]
    fn dirty_favorites_only_fav_true() {
        let (mut state, _dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, true, "hello");
        assert!(state.should_mark_sync_dirty(&item));
    }

    #[test]
    fn dirty_normal_mode_non_fav_true() {
        let (mut state, _dirty) = test_state();
        state.settings.sync_favorites_only = false;
        let item = make_item(1, ContentType::PlainText, false, "hello");
        assert!(state.should_mark_sync_dirty(&item));
    }

    #[test]
    fn dirty_image_favorite_still_false_when_image_sync_disabled() {
        let (mut state, _dirty) = test_state();
        state.settings.sync_favorites_only = false;
        let item = make_item(1, ContentType::Image, true, "img.png");
        assert!(!state.should_mark_sync_dirty(&item));
    }

    // ── save_edited_item sync_dirty ────────────────────────────────

    #[test]
    fn save_edited_item_sets_dirty_in_normal_mode() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = false;
        // Insert item into DB and in-memory list
        let item = make_item(1, ContentType::PlainText, false, "original");
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        let ok = state.save_edited_item(1, "edited", "plain");
        assert!(ok);
        assert!(
            dirty.load(Ordering::SeqCst),
            "normal mode: should set dirty"
        );
    }

    #[test]
    fn save_edited_item_sets_dirty_for_favorite_in_favorites_only() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, true, "original");
        state.db.upsert(&item).unwrap();
        state.db.set_favorite(1, true).unwrap();
        state.items.push(item);

        let ok = state.save_edited_item(1, "edited", "plain");
        assert!(ok);
        assert!(
            dirty.load(Ordering::SeqCst),
            "favorite item in fav-only mode: should set dirty"
        );
    }

    #[test]
    fn save_edited_item_skips_dirty_for_non_favorite_in_favorites_only() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, false, "original");
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        let ok = state.save_edited_item(1, "edited", "plain");
        assert!(ok);
        assert!(
            !dirty.load(Ordering::SeqCst),
            "non-favorite item in fav-only mode: should NOT set dirty"
        );
    }

    // ── new-entry editor sessions ──────────────────────────────────

    #[test]
    fn start_new_item_opens_a_blank_session() {
        let (mut state, _dirty) = test_state();
        let before = state.edit_session;

        state.start_new_item();

        assert!(state.editing_is_new);
        assert_eq!(state.editing_item_id, NEW_ITEM_ID);
        assert_eq!(state.editing_item.as_ref().unwrap().full_text, "");
        assert_ne!(state.edit_session, before, "opening must start a session");
    }

    /// Cancelling and re-opening the same item must start a new session even
    /// though the item id is unchanged — the edit panel keys off the session.
    #[test]
    fn reopening_the_same_item_starts_a_new_session() {
        let (mut state, _dirty) = test_state();
        let item = make_item(1, ContentType::PlainText, false, "original");
        state.db.upsert(&item).unwrap();
        let id = state.db.get_by_hash(item.content_hash).unwrap().unwrap().id;

        assert!(state.start_edit_item(id));
        let first = state.edit_session;
        state.cancel_edit_item();
        assert!(state.start_edit_item(id));

        assert_ne!(first, state.edit_session);
    }

    #[test]
    fn save_new_item_creates_an_entry_and_ends_the_session() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = false;
        state.start_new_item();

        let id = state.save_new_item("brand new entry", "plain_text");

        assert!(id.is_some());
        let item = state.db.get_by_id(id.unwrap()).unwrap().unwrap();
        assert_eq!(item.full_text, "brand new entry");
        assert_eq!(item.content_type, ContentType::PlainText);
        assert!(!state.editing_is_new);
        assert!(state.editing_item.is_none());
        assert!(
            state.items.iter().any(|it| it.id == id.unwrap()),
            "new entry must appear in the reloaded list"
        );
        assert!(dirty.load(Ordering::SeqCst));
    }

    #[test]
    fn save_new_item_keeps_the_editor_open_for_blank_content() {
        let (mut state, _dirty) = test_state();
        state.start_new_item();

        assert!(state.save_new_item("   \n \t ", "plain_text").is_none());
        assert!(
            state.editing_is_new,
            "editor stays open for a rejected save"
        );
        assert!(state.items.is_empty(), "nothing was written");
    }

    #[test]
    fn save_new_item_records_the_selected_editor_type() {
        let (mut state, _dirty) = test_state();
        state.start_new_item();

        let id = state.save_new_item("<p>hi</p>", "html").unwrap();

        let item = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(item.content_type, ContentType::RichText);
        assert_eq!(item.meta_type, "html");
        assert!(RichData::from_json(&item.rich_data).html.is_some());
    }

    /// An RTF entry stores a valid RTF document built from the edited text, and
    /// keeps its own type instead of degrading to plain text.
    #[test]
    fn save_new_item_records_an_rtf_payload_for_the_rtf_type() {
        let (mut state, _dirty) = test_state();
        state.start_new_item();

        let id = state.save_new_item("错误应用程序名称", "rtf").unwrap();

        let item = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(item.content_type, ContentType::RichText);
        assert_eq!(item.meta_type, "rtf");
        assert_eq!(item.display_kind(), crate::core::types::DisplayKind::Rtf);
        let rtf = RichData::from_json(&item.rich_data)
            .rtf
            .expect("the rtf payload must be stored");
        assert_eq!(
            crate::core::rtf_text::rtf_to_plain_text(&rtf),
            "错误应用程序名称"
        );
    }

    /// A plain-text edit cannot reproduce RTF formatting, so an untouched text
    /// keeps the stored payload and only an edited text rebuilds it.
    #[test]
    fn editing_an_rtf_entry_keeps_or_rebuilds_its_payload() {
        let (mut state, _dirty) = test_state();
        let original = r"{\rtf1\ansi\uc1\b \u38169?\u35823?}";
        let id = state.save_new_item("错误", "rtf").unwrap();
        state
            .db
            .update_content_with_rich_data(
                id,
                "错误",
                "rich_text",
                "rtf",
                &RichData {
                    rtf: Some(original.to_string()),
                    ..Default::default()
                }
                .to_json(),
            )
            .unwrap();

        assert!(state.save_edited_item(id, "错误", "rtf"));
        let stored = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(
            RichData::from_json(&stored.rich_data).rtf.as_deref(),
            Some(original),
            "an unmodified save keeps the original payload"
        );

        assert!(state.save_edited_item(id, "错误已改", "rtf"));
        let stored = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(stored.meta_type, "rtf");
        let rtf = RichData::from_json(&stored.rich_data).rtf.unwrap();
        assert_ne!(rtf, original);
        assert_eq!(crate::core::rtf_text::rtf_to_plain_text(&rtf), "错误已改");
    }

    /// Creating content that already exists refreshes that row (upsert by
    /// content hash) instead of leaving two rows with the same hash.
    #[test]
    fn save_new_item_refreshes_existing_content_instead_of_duplicating() {
        let (mut state, _dirty) = test_state();
        state.start_new_item();
        let first = state.save_new_item("duplicate me", "plain_text").unwrap();

        state.start_new_item();
        let second = state.save_new_item("duplicate me", "plain_text").unwrap();

        assert_eq!(first, second);
        assert_eq!(state.items.len(), 1, "no duplicate row for the same hash");
    }

    /// A file row hashes its path strings, so a hand-typed path produces the
    /// same hash without being the same content. Refreshing it would rewrite
    /// the row as text and drop its `file_data`, so the save is refused and the
    /// file row is left untouched.
    #[test]
    fn save_new_item_refuses_a_path_owned_by_a_file_row() {
        let (mut state, _dirty) = test_state();
        let path = "/tmp/clippi-report.pdf";
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        std::hash::Hash::hash(&path, &mut hasher);
        let mut file_item = make_item(1, ContentType::File, false, "clippi-report.pdf");
        file_item.content_hash = std::hash::Hasher::finish(&hasher);
        file_item.file_data =
            r#"[{"name":"clippi-report.pdf","path":"/tmp/clippi-report.pdf","is_dir":false}]"#
                .to_string();
        state.db.upsert(&file_item).unwrap();

        state.start_new_item();
        assert!(state.save_new_item(path, "plain_text").is_none());
        assert!(state.toast_is_warning);
        assert!(
            state.editing_is_new,
            "editor stays open for a rejected save"
        );

        let stored = state
            .db
            .get_by_hash(file_item.content_hash)
            .unwrap()
            .unwrap();
        assert_eq!(stored.content_type, ContentType::File);
        assert_eq!(stored.full_text, "clippi-report.pdf");
        assert!(stored.file_data.contains("clippi-report.pdf"));
    }

    /// A note of only whitespace is not a note: the maintenance predicate tests
    /// `note = ''`, so storing the space verbatim would exempt the row from
    /// every automatic cleanup and from the default "clear data" selection.
    #[test]
    fn update_note_trims_whitespace_instead_of_storing_it() {
        let (mut state, _dirty) = test_state();
        let item = make_item(1, ContentType::PlainText, false, "hello");
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.update_note(1, "   ");

        let stored = state.db.get_by_id(1).unwrap().unwrap();
        assert_eq!(stored.note, "", "a whitespace-only note clears the note");

        state.update_note(1, "  keep me  ");
        let stored = state.db.get_by_id(1).unwrap().unwrap();
        assert_eq!(stored.note, "keep me");
    }

    /// A hand-written entry is attributed to Clippi itself, not to whichever
    /// application happened to be frontmost while the user typed.
    #[test]
    fn save_new_item_records_clippi_as_the_source_app() {
        let (mut state, _dirty) = test_state();
        state.start_new_item();

        let id = state.save_new_item("typed by hand", "plain_text").unwrap();

        let item = state.db.get_by_id(id).unwrap().unwrap();
        assert_eq!(item.source_app_name, I18nKey::TitlebarAppName.text());
        assert!(
            !item.source_app_icon.is_empty(),
            "the app icon travels with the entry"
        );
        assert!(
            item.source_app_icon.len() < 256 * 1024,
            "the icon must stay within the inline budget the list keeps"
        );
    }

    /// A colour typed by hand dedupes on its normalized value exactly like a
    /// copied one, so it refreshes that row instead of adding a duplicate.
    #[test]
    fn save_new_item_refreshes_a_captured_color_row() {
        let (mut state, _dirty) = test_state();
        let color = crate::core::color::detect_color("#FF0000").unwrap();
        let mut captured = make_item(1, ContentType::PlainText, false, "#FF0000");
        captured.content_hash = crate::core::color::color_content_hash(color);
        captured.meta_type = "color".to_string();
        state.db.upsert(&captured).unwrap();

        state.start_new_item();
        let id = state.save_new_item("#ff0000", "color").unwrap();

        assert_eq!(id, 1, "the captured row is refreshed, not duplicated");
        assert_eq!(state.items.len(), 1, "no duplicate row for the same colour");
        assert_eq!(state.db.get_by_id(id).unwrap().unwrap().meta_type, "color");
    }

    /// Refreshing an existing favorite is a change to a favorite, so
    /// "favorites only" sync has to publish it even though the entry being
    /// saved was built as an ordinary, non-favorite one.
    #[test]
    fn save_new_item_marks_a_refreshed_favorite_dirty_in_favorites_only_mode() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let mut favorite = make_item(1, ContentType::PlainText, true, "keep me");
        favorite.content_hash = AppState::hash_text("keep me");
        state.db.upsert(&favorite).unwrap();
        // `upsert` inserts without the favorite flag, so mark it the way the UI does.
        state.db.toggle_favorite(1).unwrap();
        state.reload_items();

        state.start_new_item();
        let id = state.save_new_item("keep me", "plain_text").unwrap();

        assert_eq!(id, 1, "the favorite row is refreshed");
        assert!(
            dirty.load(Ordering::SeqCst),
            "a refreshed favorite is in sync scope"
        );
    }

    // ── delete_tag ─────────────────────────────────

    #[test]
    fn quick_search_uses_full_content_and_scans_past_initial_page() {
        let (mut state, _dirty) = test_state();
        state.settings.max_items = 0;
        let text = format!("{} hiddenneedle", "x".repeat(12_000));
        let older_id = insert_item_at_age(&mut state, 1, true, &text, 1000);
        for id in 2..=206 {
            insert_item_at_age(&mut state, id, true, &format!("recent {id}"), id);
        }
        state.set_quick_window_visible(true);
        state.reload_quick_items();
        assert!(state.quick_items().iter().any(|item| item.id == older_id));
        state.set_quick_keyword("hiddenneedle");
        assert_eq!(
            state
                .quick_items()
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![older_id]
        );
        state.set_keyword("hiddenneedle");
        assert_eq!(
            state.items.iter().map(|item| item.id).collect::<Vec<_>>(),
            vec![older_id]
        );
        state.set_quick_keyword("");
        assert_eq!(state.quick_items().len(), 206);
    }

    #[test]
    fn quick_unfavorite_removes_item_from_favorites_panel() {
        let (mut state, _) = test_state();
        let recent = insert_item_at_age(&mut state, 1, false, "recent", 5);
        let favorite = insert_item_at_age(&mut state, 2, true, "older favorite", 10);
        state.set_quick_window_visible(true);
        state.reload_quick_items();
        assert_eq!(
            state
                .quick_items()
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![favorite]
        );
        state.quick_toggle_item_favorite(favorite);
        assert!(state.quick_items().is_empty());
        assert!(state.db.get_by_id(recent).unwrap().is_some());
        assert!(!state.db.get_by_id(favorite).unwrap().unwrap().is_favorite);
    }

    /// 关键词归属各自的搜索框：主窗口的搜索词不进入快速窗口。
    #[test]
    fn a_main_window_keyword_stays_out_of_the_quick_window() {
        let (mut state, _dirty) = test_state();
        // An open popup owns a separate page; that page is what this test
        // checks stays unfiltered by the main window's keyword.
        state.set_quick_window_visible(true);
        insert_item_at_age(&mut state, 1, true, "alpha", 1);
        insert_item_at_age(&mut state, 2, true, "beta", 2);
        state.filters.set_keyword("alpha");
        state.reload_items();

        assert_eq!(state.items.len(), 1);
        assert_eq!(state.quick_items().len(), 2, "快速窗口仍显示自身那一页");

        // Clearing the history query leaves favorites-panel results independent.
        state.set_keyword("");
        assert_eq!(state.items.len(), 2);
        assert_eq!(state.quick_items().len(), 2);
    }

    /// 「仅热键」仅主窗口可切换，快速窗口不受其影响。
    #[test]
    fn a_main_window_hotkeys_filter_stays_out_of_the_quick_window() {
        let (mut state, _dirty) = test_state();
        // The popup is open, so a main-window reload refreshes its page.
        state.set_quick_window_visible(true);
        insert_item_at_age(&mut state, 1, true, "alpha", 1);
        state.filters.toggle_hotkeys_only();
        state.reload_items();

        assert!(state.items.is_empty(), "没有条目设置独立快捷键");
        assert_eq!(state.quick_items().len(), 1);
    }

    #[test]
    fn keyword_search_requires_all_space_separated_terms() {
        let (mut state, _dirty) = test_state();
        state
            .db
            .upsert(&make_item(
                1,
                ContentType::PlainText,
                false,
                "railway ticket order",
            ))
            .unwrap();
        state
            .db
            .upsert(&make_item(
                2,
                ContentType::PlainText,
                false,
                "railway notice",
            ))
            .unwrap();

        state.filters.set_keyword("railway order");
        state.reload_items();

        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].full_text, "railway ticket order");
    }

    #[test]
    fn keyword_search_matches_cached_page_title() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(1, ContentType::PlainText, false, "https://example.com/a");
        item.meta_type = "link".to_string();
        item.rich_data = RichData {
            page_title: Some("Railway Order Details".to_string()),
            ..Default::default()
        }
        .to_json();
        state.db.upsert(&item).unwrap();

        state.filters.set_keyword("order details");
        state.reload_items();

        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].full_text, "https://example.com/a");
    }

    #[test]
    fn keyword_search_keeps_match_after_preview_truncation() {
        let (mut state, _dirty) = test_state();
        let content = format!("{} tailmatch", "x".repeat(LIST_FULL_TEXT_LIMIT + 512));
        let item = make_item(1, ContentType::PlainText, false, &content);
        state.db.upsert(&item).unwrap();

        state.filters.set_keyword("tailmatch");
        state.reload_items();

        assert_eq!(state.items.len(), 1);
        assert!(state.items[0].full_text.len() <= LIST_FULL_TEXT_LIMIT);
    }

    #[test]
    fn list_reload_keeps_preview_light_and_db_full_item_intact() {
        let (mut state, _dirty) = test_state();
        let full_text = "x".repeat(12_000);
        let html = format!("<p>{}</p>", "h".repeat(8_000));
        let mut item = make_item(1, ContentType::RichText, false, &full_text);
        item.meta_type = "html".to_string();
        item.rich_data = RichData {
            html: Some(html.clone()),
            page_title: Some("t".repeat(3_000)),
            ..Default::default()
        }
        .to_json();
        item.note = "n".repeat(3_000);
        item.source_app_name = "Example".to_string();
        item.source_app_icon = "a".repeat(10_000);
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();

        state.reload_items();

        assert_eq!(state.items.len(), 1);
        let preview = &state.items[0];
        assert!(preview.full_text.len() <= LIST_FULL_TEXT_LIMIT);
        assert!(preview.note.len() <= LIST_NOTE_LIMIT);
        assert_eq!(preview.source_app_icon.len(), 10_000);
        let rich_preview = RichData::from_json(&preview.rich_data);
        assert!(rich_preview.html.unwrap().len() <= LIST_RICH_HTML_LIMIT);
        assert!(rich_preview.page_title.unwrap().len() <= LIST_RICH_AUX_LIMIT);

        let full = state.db.get_by_hash(hash).unwrap().unwrap();
        assert_eq!(full.full_text.len(), full_text.len());
        assert_eq!(RichData::from_json(&full.rich_data).html.unwrap(), html);
        assert_eq!(full.source_app_icon.len(), 10_000);
    }

    /// Issue #91: the list preview must keep the visible fragment of a
    /// Word/WPS payload, and the SQL projection and the in-memory shrink must
    /// agree on how the payload is bounded.
    #[test]
    fn list_reload_keeps_office_fragment_inside_the_rich_preview() {
        let (mut state, _dirty) = test_state();
        let html = crate::core::html_text::office_fragment_html_fixture();
        let mut item = make_item(1, ContentType::RichText, false, "效果良好");
        item.meta_type = "html".to_string();
        item.rich_data = RichData {
            html: Some(html.clone()),
            ..Default::default()
        }
        .to_json();
        state.db.upsert(&item).unwrap();

        state.reload_items();

        assert_eq!(state.items.len(), 1);
        let preview = RichData::from_json(&state.items[0].rich_data).html.unwrap();
        assert_eq!(
            preview,
            html_text::preview_html(&html, LIST_RICH_HTML_LIMIT)
        );
        assert_eq!(html_text::visible_text(&preview), "效果良好");
        assert!(!preview.contains("LatentStyles"));
    }

    /// The SQL projection (`Database::load_filtered_list`) and
    /// `html_text::preview_html` bound the payload with one rule; the keyword
    /// page path loads full rows and shrinks them in memory, so a divergence
    /// would make the same item render differently per search state.
    #[test]
    fn list_projection_and_in_memory_shrink_agree_on_rich_previews() {
        let shapes = [
            // Office metadata ahead of the fragment (issue #91).
            crate::core::html_text::office_fragment_html_fixture(),
            // Small head: the stylesheet must survive inside the budget.
            format!(
                r#"<html><head><style>.et2{{color:#ff6600}}</style></head><body><!--StartFragment--><table><tr><td class=et2>测试文本</td></tr></table><!--EndFragment--></body></html>{}"#,
                "x".repeat(5000)
            ),
            // Fragment past the reserve, stylesheet too large to keep.
            format!(
                r#"<html><head><style>.et2{{color:#ff6600}}</style>{}</head><body><!--StartFragment--><p>测试文本</p><!--EndFragment--></body></html>"#,
                "y".repeat(5000)
            ),
            // No fragment marker at all: the leading cut still applies.
            format!("<p>{}</p>", "z".repeat(9000)),
            // Payload that fits the budget unchanged.
            format!("<p>{}</p>", "w".repeat(1000)),
        ];

        for (index, html) in shapes.iter().enumerate() {
            let (mut state, _dirty) = test_state();
            let id = index as i64 + 1;
            let mut item = make_item(id, ContentType::RichText, false, "测试文本");
            item.meta_type = "html".to_string();
            item.rich_data = RichData {
                html: Some(html.clone()),
                ..Default::default()
            }
            .to_json();
            state.db.upsert(&item).unwrap();

            state.reload_items();

            let projected = RichData::from_json(&state.items[0].rich_data).html.unwrap();
            assert_eq!(
                projected,
                html_text::preview_html(html, LIST_RICH_HTML_LIMIT),
                "shape {index} diverged"
            );
            assert!(projected.chars().count() <= LIST_RICH_HTML_LIMIT);

            let mut in_memory = item.clone();
            shrink_item_for_list(&mut in_memory);
            assert_eq!(
                RichData::from_json(&in_memory.rich_data).html.unwrap(),
                projected,
                "shape {index} diverged between SQL and in-memory shrink"
            );
        }
    }

    #[test]
    fn keyword_search_html_uses_visible_text_not_markup_attributes() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(1, ContentType::RichText, false, "plain fallback");
        item.meta_type = "html".to_string();
        item.rich_data = RichData {
            html: Some(r#"<div data-key="hidden">plain visible text</div>"#.to_string()),
            ..Default::default()
        }
        .to_json();
        state.db.upsert(&item).unwrap();

        state.filters.set_keyword("key");
        state.reload_items();
        assert_eq!(state.items.len(), 0);

        state.filters.set_keyword("visible");
        state.reload_items();
        assert_eq!(state.items.len(), 1);
    }

    #[test]
    fn keyword_search_html_full_text_ignores_markup_attributes() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(
            1,
            ContentType::RichText,
            false,
            r#"<div data-key="api">plain visible text</div>"#,
        );
        item.meta_type = "html".to_string();
        state.db.upsert(&item).unwrap();

        state.filters.set_keyword("api");
        state.reload_items();

        assert_eq!(state.items.len(), 0);
    }

    #[test]
    fn keyword_search_html_full_text_matches_visible_substring() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(
            1,
            ContentType::RichText,
            false,
            r#"<div><span style="color:#bbbebf"> rapid=</span><span style="color:#569cd6">false</span></div>"#,
        );
        item.meta_type = "html".to_string();
        state.db.upsert(&item).unwrap();

        state.filters.set_keyword("api");
        state.reload_items();

        assert_eq!(state.items.len(), 1);
    }

    #[test]
    fn keyword_search_html_matches_visible_text_inside_rich_data() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(1, ContentType::RichText, false, "plain fallback");
        item.meta_type = "html".to_string();
        item.rich_data = RichData {
            html: Some(r#"<div><span style="color:#ff00aa">API Key</span></div>"#.to_string()),
            ..Default::default()
        }
        .to_json();
        state.db.upsert(&item).unwrap();

        state.filters.set_keyword("key");
        state.reload_items();

        assert_eq!(state.items.len(), 1);
    }

    #[test]
    fn keyword_search_matches_non_ascii_rich_text_outside_full_text() {
        let (mut state, _dirty) = test_state();
        let mut item = make_item(1, ContentType::RichText, false, "plain preview");
        item.rich_data = RichData {
            html: Some("<p>富文本命中</p>".to_string()),
            ..Default::default()
        }
        .to_json();
        state.db.upsert(&item).unwrap();

        state.filters.set_keyword("富文本");
        state.reload_items();

        assert_eq!(state.items.len(), 1);
        assert_eq!(state.items[0].full_text, "plain preview");
    }

    #[test]
    fn keyword_search_matches_note_with_pinyin_and_initials() {
        let (mut state, _dirty) = test_state();
        let item = make_item(1, ContentType::PlainText, false, "普通正文内容");
        state.db.upsert(&item).unwrap();
        let item_id = state.db.get_by_hash(item.content_hash).unwrap().unwrap().id;
        // 模拟真实流程：通过 update_note 写入备注
        state.db.update_note(item_id, "工作计划").unwrap();
        state.reload_items();

        // 直接文本匹配
        state.filters.set_keyword("工作");
        state.reload_items();
        assert_eq!(state.items.len(), 1, "直接文本匹配失败");

        // 全拼匹配: gongzuo
        state.filters.set_keyword("gongzuo");
        state.reload_items();
        assert_eq!(state.items.len(), 1, "全拼匹配失败");

        // 首字母匹配: gzjh
        state.filters.set_keyword("gzjh");
        state.reload_items();
        assert_eq!(state.items.len(), 1, "首字母全匹配失败");

        // 部分首字母匹配: gz
        state.filters.set_keyword("gz");
        state.reload_items();
        assert_eq!(state.items.len(), 1, "部分首字母匹配失败");

        // 确认备注字段中的中文匹配不依赖正文
        state.filters.set_keyword("计划");
        state.reload_items();
        assert_eq!(state.items.len(), 1, "备注中文匹配失败");

        // 确保未写入备注的不匹配
        state.filters.set_keyword("xyznotexist");
        state.reload_items();
        assert_eq!(state.items.len(), 0, "不应匹配的关键词却匹配了");
    }

    // ── toggle_favorite ALWAYS sets dirty ──────────────────────────

    #[test]
    fn toggle_favorite_always_sets_dirty_even_favorites_only() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, false, "hello");
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.toggle_favorite(1);
        assert!(
            dirty.load(Ordering::SeqCst),
            "toggle_favorite should always set dirty (tombstones)"
        );
    }

    #[test]
    fn delete_item_skips_tombstone_outside_sync_scope() {
        // favorites_only=true, item not favorited → outside sync scope
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, false, "hello");
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.delete_item(1);
        assert!(
            !state.db.is_item_tombstoned(hash).unwrap(),
            "delete outside sync scope should NOT record tombstone"
        );
        assert!(
            !dirty.load(Ordering::SeqCst),
            "delete outside sync scope should NOT set dirty (no tombstone needed)"
        );
    }

    #[test]
    fn delete_item_records_tombstone_in_sync_scope() {
        // Normal mode: PlainText item → in sync scope
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = false;
        let item = make_item(1, ContentType::PlainText, false, "hello");
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.delete_item(1);
        assert!(
            state.db.is_item_tombstoned(hash).unwrap(),
            "delete in sync scope should record tombstone"
        );
        assert!(
            dirty.load(Ordering::SeqCst),
            "delete in sync scope should set dirty (tombstone)"
        );
    }

    #[test]
    fn delete_item_skips_tombstone_for_image_when_image_sync_disabled() {
        let (mut state, dirty) = test_state();
        let item = make_item(1, ContentType::Image, false, "image_data");
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.delete_item(1);
        assert!(
            !state.db.is_item_tombstoned(hash).unwrap(),
            "delete image should NOT record tombstone"
        );
        assert!(
            !dirty.load(Ordering::SeqCst),
            "delete image should NOT set dirty"
        );
    }

    #[test]
    fn delete_item_records_tombstone_for_image_when_image_sync_enabled() {
        let (mut state, dirty) = test_state();
        state.settings.sync_include_images = true;
        state.settings.sync_favorites_only = false;
        let item = make_item(1, ContentType::Image, false, "image_data");
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.delete_item(1);
        assert!(
            state.db.is_item_tombstoned(hash).unwrap(),
            "delete synced image should record tombstone"
        );
        assert!(
            dirty.load(Ordering::SeqCst),
            "delete synced image should set dirty"
        );
    }

    #[test]
    fn batch_delete_records_tombstones_only_for_sync_scope() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;

        let favorite = make_item(1, ContentType::PlainText, true, "favorite");
        let non_favorite = make_item(2, ContentType::PlainText, false, "non-favorite");
        let image = make_item(3, ContentType::Image, true, "image_data");
        let favorite_hash = favorite.content_hash;
        let non_favorite_hash = non_favorite.content_hash;
        let image_hash = image.content_hash;

        state.db.upsert(&favorite).unwrap();
        state.db.upsert(&non_favorite).unwrap();
        state.db.upsert(&image).unwrap();
        let favorite_id = state.db.get_by_hash(favorite_hash).unwrap().unwrap().id;
        let non_favorite_id = state.db.get_by_hash(non_favorite_hash).unwrap().unwrap().id;
        let image_id = state.db.get_by_hash(image_hash).unwrap().unwrap().id;
        state.db.set_favorite(favorite_id, true).unwrap();
        state.db.set_favorite(image_id, true).unwrap();
        state.items.extend([favorite, non_favorite, image]);
        state.selected_ids = vec![favorite_id, non_favorite_id, image_id];

        state.batch_delete();

        assert!(state.db.is_item_tombstoned(favorite_hash).unwrap());
        assert!(!state.db.is_item_tombstoned(non_favorite_hash).unwrap());
        assert!(!state.db.is_item_tombstoned(image_hash).unwrap());
        assert!(
            dirty.load(Ordering::SeqCst),
            "batch delete should set dirty when at least one selected item is in sync scope"
        );
    }

    #[test]
    fn batch_delete_skips_dirty_and_tombstones_when_all_items_outside_sync_scope() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;

        let non_favorite = make_item(1, ContentType::PlainText, false, "non-favorite");
        let image = make_item(2, ContentType::Image, true, "image_data");
        let non_favorite_hash = non_favorite.content_hash;
        let image_hash = image.content_hash;

        state.db.upsert(&non_favorite).unwrap();
        state.db.upsert(&image).unwrap();
        let non_favorite_id = state.db.get_by_hash(non_favorite_hash).unwrap().unwrap().id;
        let image_id = state.db.get_by_hash(image_hash).unwrap().unwrap().id;
        state.db.set_favorite(image_id, true).unwrap();
        state.items.extend([non_favorite, image]);
        state.selected_ids = vec![non_favorite_id, image_id];

        state.batch_delete();

        assert!(!state.db.is_item_tombstoned(non_favorite_hash).unwrap());
        assert!(!state.db.is_item_tombstoned(image_hash).unwrap());
        assert!(
            !dirty.load(Ordering::SeqCst),
            "batch delete outside sync scope should NOT set dirty"
        );
    }

    #[test]
    fn batch_delete_queues_custom_hotkeys_for_unregister() {
        let (mut state, _dirty) = test_state();

        let mut item = make_item(1, ContentType::PlainText, false, "hotkey item");
        item.custom_hotkey = "Ctrl+Alt+1".to_string();
        let hash = item.content_hash;
        state.db.upsert(&item).unwrap();
        let item_id = state.db.get_by_hash(hash).unwrap().unwrap().id;
        state.db.set_item_hotkey(item_id, "Ctrl+Alt+1", "").unwrap();
        state
            .items
            .push(state.db.get_by_id(item_id).unwrap().unwrap());
        state.selected_ids = vec![item_id];

        state.batch_delete();

        assert_eq!(state.pending_hotkey_unregister, vec![item_id]);
    }

    #[test]
    fn merge_selected_items_rejects_non_text_items() {
        let (mut state, _dirty) = test_state();
        let text = make_item(1, ContentType::PlainText, false, "text");
        let image = make_item(2, ContentType::Image, false, "image_data");
        let text_hash = text.content_hash;
        let image_hash = image.content_hash;

        state.db.upsert(&text).unwrap();
        state.db.upsert(&image).unwrap();
        let text_id = state.db.get_by_hash(text_hash).unwrap().unwrap().id;
        let image_id = state.db.get_by_hash(image_hash).unwrap().unwrap().id;
        state.reload_items();
        state.selected_ids = vec![text_id, image_id];

        assert!(!state.can_merge_selected_items());
        assert!(state.merge_selected_items().is_none());
        state.reload_items();
        assert_eq!(state.items.len(), 2);
    }

    #[test]
    fn merge_selected_items_creates_new_entry_even_when_text_already_exists() {
        let (mut state, _dirty) = test_state();
        let existing = make_item(1, ContentType::PlainText, false, "ab");
        let first = make_item(2, ContentType::PlainText, false, "a");
        let second = make_item(3, ContentType::PlainText, false, "b");
        let existing_hash = existing.content_hash;
        let first_hash = first.content_hash;
        let second_hash = second.content_hash;

        state.db.upsert(&existing).unwrap();
        state.db.upsert(&first).unwrap();
        state.db.upsert(&second).unwrap();
        let existing_id = state.db.get_by_hash(existing_hash).unwrap().unwrap().id;
        let first_id = state.db.get_by_hash(first_hash).unwrap().unwrap().id;
        let second_id = state.db.get_by_hash(second_hash).unwrap().unwrap().id;
        state.reload_items();
        state.selected_ids = vec![first_id, second_id];

        assert!(state.can_merge_selected_items());
        let merged_id = state.merge_selected_items().unwrap();

        assert_ne!(merged_id, existing_id);
        let merged = state.db.get_by_id(merged_id).unwrap().unwrap();
        assert_eq!(merged.full_text, "ab");
        assert_eq!(
            state
                .items
                .iter()
                .filter(|item| item.full_text == "ab")
                .count(),
            2
        );
    }

    // ── update_note sync_dirty ─────────────────────────────────────

    #[test]
    fn update_note_sets_dirty_in_normal_mode() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = false;
        let item = make_item(1, ContentType::PlainText, true, "hello");
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.update_note(1, "new note");
        assert!(
            dirty.load(Ordering::SeqCst),
            "normal mode: should set dirty"
        );
    }

    #[test]
    fn update_note_skips_dirty_for_non_favorite_in_favorites_only() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, false, "hello");
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.update_note(1, "new note");
        assert!(
            !dirty.load(Ordering::SeqCst),
            "non-favorite in fav-only: should NOT set dirty"
        );
    }

    #[test]
    fn update_note_sets_dirty_for_favorite_in_favorites_only() {
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = true;
        let item = make_item(1, ContentType::PlainText, true, "hello");
        state.db.upsert(&item).unwrap();
        state.items.push(item);

        state.update_note(1, "new note");
        assert!(
            dirty.load(Ordering::SeqCst),
            "favorite in fav-only: should set dirty"
        );
    }

    // ── P0: usage-path performance baseline ────────────────────────
    // Machine-timed, ignored by default (run with --ignored --nocapture).
    // Measures single/batch usage-time updates against a 10,000-item
    // history. The P1 signature change of touch_item_usage adapts the call
    // sites below; scenarios and statistics stay unchanged.

    fn baseline_median_us(samples: &[u128]) -> u128 {
        let mut sorted = samples.to_vec();
        sorted.sort_unstable();
        sorted[sorted.len() / 2]
    }

    /// Warm up (2 runs), then measure `runs` iterations; returns (mean, median) µs.
    fn baseline_scenario<F: FnMut()>(mut op: F, runs: usize) -> (u128, u128) {
        for _ in 0..2 {
            op();
        }
        let mut samples = Vec::with_capacity(runs);
        for _ in 0..runs {
            let start = std::time::Instant::now();
            op();
            samples.push(start.elapsed().as_micros());
        }
        let mean = samples.iter().sum::<u128>() / samples.len() as u128;
        (mean, baseline_median_us(&samples))
    }

    #[test]
    #[ignore = "machine-timed usage-path baseline; run with --ignored --nocapture"]
    fn usage_performance_baseline() {
        let (mut state, _dirty) = test_state();
        let mut ids = Vec::with_capacity(10_000);
        for i in 0..10_000i64 {
            ids.push(insert_item_at_age(
                &mut state,
                1000 + i,
                false,
                &format!("usage item {i}"),
                10_000 - i,
            ));
        }
        state.reload_items();
        assert_eq!(state.items.len(), 200, "default list window is 200");

        // Reload-detection signal: delete the oldest item (outside the list
        // window) without reloading. A full reload during a usage update
        // refreshes clearable_history_count from 10000 to 9999.
        state.db.delete_item(ids[0]).unwrap();
        let stale_count = state.clearable_history_count;
        assert_eq!(stale_count, 10_000);

        let newest_id = state.items[0].id;
        let newest_item = state.db.get_by_id(newest_id).unwrap().unwrap();
        let runs = 10;

        // Default updated_at order: single touch.
        let (mean, median) = baseline_scenario(|| state.touch_item_usage(&newest_item), runs);
        let reload_detected = state.clearable_history_count != stale_count;
        println!(
            "single touch (updated_at order): mean {mean} µs, median {median} µs, full reload detected: {reload_detected}"
        );

        // created_at order: positions must not change.
        state.settings.sort_by_created = true;
        state.reload_items();
        let before: Vec<i64> = state.items.iter().map(|it| it.id).collect();
        let (mean, median) = baseline_scenario(|| state.touch_item_usage(&newest_item), runs);
        let after: Vec<i64> = state.items.iter().map(|it| it.id).collect();
        println!(
            "single touch (created_at order): mean {mean} µs, median {median} µs, order unchanged: {}",
            before == after
        );

        // Favorites-first keyword search: touch inside the favorite group.
        state.settings.sort_by_created = false;
        state.settings.search_favorites_first = true;
        state.filters.set_keyword("usage item 9");
        state.reload_items();
        let fav_id = state.items[0].id;
        state.db.toggle_favorite(fav_id).unwrap();
        state.reload_items();
        assert_eq!(state.items[0].id, fav_id, "favorite leads the group");
        let fav_item = state.db.get_by_id(fav_id).unwrap().unwrap();
        let (mean, median) = baseline_scenario(|| state.touch_item_usage(&fav_item), runs);
        println!("single touch (favorites-first search): mean {mean} µs, median {median} µs");

        // Batch usage updates (the shared batch method used by batch_paste).
        let batch_20: Vec<ClipboardItem> = state
            .items
            .iter()
            .take(20)
            .filter_map(|it| state.db.get_by_id(it.id).ok().flatten())
            .collect();
        let batch_100: Vec<ClipboardItem> = state
            .items
            .iter()
            .take(100)
            .filter_map(|it| state.db.get_by_id(it.id).ok().flatten())
            .collect();
        let (mean, median) = baseline_scenario(|| state.touch_items_usage(&batch_20), runs);
        println!("batch usage update (20 items): mean {mean} µs, median {median} µs");
        let (mean, median) = baseline_scenario(|| state.touch_items_usage(&batch_100), runs);
        println!("batch usage update (100 items): mean {mean} µs, median {median} µs");
    }

    // ── Usage-path incremental updates (P1/P2) ─────────────────────

    #[test]
    fn usage_touch_on_file_db_remains_responsive_while_another_writer_holds_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("usage.db");
        let (mut state, dirty) = test_state();
        state.db = Database::open(path.to_str().unwrap()).unwrap();
        state.settings.sync_favorites_only = false;
        let id = insert_item_at_age(&mut state, 1, false, "old", 100);
        state.reload_items();
        let item = state.db.get_by_id(id).unwrap().unwrap();
        let other = rusqlite::Connection::open(&path).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let started = std::time::Instant::now();
        state.touch_item_usage(&item);
        assert!(started.elapsed() < std::time::Duration::from_millis(250));
        assert!(state.items[0].updated_at > item.updated_at);
        other.execute_batch("COMMIT").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while !dirty.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(dirty.load(Ordering::SeqCst));
        assert_eq!(
            state.items[0].updated_at,
            state.db.get_by_id(id).unwrap().unwrap().updated_at
        );
    }

    #[test]
    fn usage_touch_moves_item_to_front_in_updated_at_order() {
        let (mut state, _dirty) = test_state();
        let id_old = insert_item_at_age(&mut state, 1, false, "oldest", 100);
        insert_item_at_age(&mut state, 2, false, "middle", 50);
        insert_item_at_age(&mut state, 3, false, "newest", 10);
        state.reload_items();
        assert_eq!(item_texts(&state), vec!["newest", "middle", "oldest"]);

        let item = state.db.get_by_id(id_old).unwrap().unwrap();
        state.touch_item_usage(&item);

        assert_eq!(item_texts(&state), vec!["oldest", "newest", "middle"]);
        assert_eq!(
            state.items[0].updated_at,
            state.db.get_by_id(id_old).unwrap().unwrap().updated_at
        );
        // The touched id is recorded for the list view to consume.
        assert_eq!(state.last_usage_touched_ids, vec![id_old]);
        assert_eq!(state.take_usage_sync_request(), (vec![id_old], false));
        assert!(state.last_usage_touched_ids.is_empty());
    }

    #[test]
    fn usage_sync_request_accumulates_until_consumed() {
        let (mut state, _dirty) = test_state();
        let id_a = insert_item_at_age(&mut state, 1, false, "a", 20);
        let id_b = insert_item_at_age(&mut state, 2, false, "b", 10);
        state.reload_items();

        let item_a = state.db.get_by_id(id_a).unwrap().unwrap();
        state.touch_item_usage(&item_a);
        let item_b = state.db.get_by_id(id_b).unwrap().unwrap();
        state.touch_item_usage(&item_b);
        // Touching the same item again must not duplicate the pending id.
        state.touch_item_usage(&item_a);

        assert_eq!(state.take_usage_sync_request(), (vec![id_a, id_b], false));
        assert_eq!(state.take_usage_sync_request(), (Vec::new(), false));
    }

    #[test]
    fn full_usage_sync_request_supersedes_pending_ids() {
        let (mut state, _dirty) = test_state();
        state.last_usage_touched_ids = vec![1, 2];
        state.usage_sync_requires_full_reload = true;

        assert_eq!(state.take_usage_sync_request(), (vec![1, 2], true));
        assert_eq!(state.take_usage_sync_request(), (Vec::new(), false));

        state.last_usage_touched_ids = vec![3];
        state.usage_sync_requires_full_reload = true;
        state.clear_usage_sync_request();
        assert_eq!(state.take_usage_sync_request(), (Vec::new(), false));
    }

    #[test]
    fn usage_touch_keeps_order_in_created_at_sort() {
        let (mut state, _dirty) = test_state();
        let id = insert_item_at_age(&mut state, 1, false, "a", 100);
        insert_item_at_age(&mut state, 2, false, "b", 50);
        insert_item_at_age(&mut state, 3, false, "c", 10);
        state.settings.sort_by_created = true;
        state.reload_items();
        let before: Vec<i64> = state.items.iter().map(|it| it.id).collect();

        let item = state.db.get_by_id(id).unwrap().unwrap();
        state.touch_item_usage(&item);

        let after: Vec<i64> = state.items.iter().map(|it| it.id).collect();
        assert_eq!(before, after);
        let touched = state.items.iter().find(|it| it.id == id).unwrap();
        assert!(touched.updated_at > touched.created_at);
    }

    #[test]
    fn usage_touch_reorders_only_inside_favorites_first_groups() {
        let (mut state, _dirty) = test_state();
        state.settings.search_favorites_first = true;
        let fav_old = insert_item_at_age(&mut state, 1, true, "k fav old", 100);
        insert_item_at_age(&mut state, 2, false, "k reg new", 10);
        insert_item_at_age(&mut state, 3, true, "k fav new", 50);
        insert_item_at_age(&mut state, 4, false, "k reg old", 200);
        state.filters.set_keyword("k");
        state.reload_items();
        assert_eq!(
            item_texts(&state),
            vec!["k fav new", "k fav old", "k reg new", "k reg old"]
        );

        let item = state.db.get_by_id(fav_old).unwrap().unwrap();
        state.touch_item_usage(&item);

        // The favorite moved inside its group; the regular group is untouched.
        assert_eq!(
            item_texts(&state),
            vec!["k fav old", "k fav new", "k reg new", "k reg old"]
        );
    }

    #[test]
    fn usage_touch_never_inserts_items_outside_current_result() {
        let (mut state, _dirty) = test_state();
        insert_item_at_age(&mut state, 1, false, "k visible one", 100);
        insert_item_at_age(&mut state, 2, false, "k visible two", 50);
        let hidden = insert_item_at_age(&mut state, 99, false, "hidden ghost", 10);
        state.filters.set_keyword("k");
        state.reload_items();
        let before: Vec<i64> = state.items.iter().map(|it| it.id).collect();
        assert!(!before.contains(&hidden));

        let item = state.db.get_by_id(hidden).unwrap().unwrap();
        state.touch_item_usage(&item);

        let after: Vec<i64> = state.items.iter().map(|it| it.id).collect();
        assert_eq!(before, after);
        // The database side is updated even though the list result excludes it.
        let db_updated = state.db.get_by_id(hidden).unwrap().unwrap().updated_at;
        let now = chrono::Utc::now();
        assert!((now - db_updated).num_seconds().abs() < 5);
        assert_eq!(state.last_usage_touched_ids, vec![hidden]);
    }

    #[test]
    fn batch_usage_touch_dedupes_ids_and_reorders_once() {
        let (mut state, _dirty) = test_state();
        let id_a = insert_item_at_age(&mut state, 1, false, "a", 100);
        let id_b = insert_item_at_age(&mut state, 2, false, "b", 50);
        let id_c = insert_item_at_age(&mut state, 3, false, "c", 10);
        state.reload_items();
        assert_eq!(item_texts(&state), vec!["c", "b", "a"]);

        // Duplicate ids in the batch must not duplicate in-memory entries.
        let items: Vec<ClipboardItem> = [id_a, id_b, id_c, id_a]
            .iter()
            .filter_map(|&id| state.db.get_by_id(id).ok().flatten())
            .collect();
        state.touch_items_usage(&items);

        assert_eq!(state.items.len(), 3);
        assert_eq!(item_texts(&state), vec!["c", "b", "a"]); // stable: all share the new timestamp
        let times: std::collections::HashSet<chrono::DateTime<chrono::Utc>> =
            state.items.iter().map(|it| it.updated_at).collect();
        assert_eq!(times.len(), 1);
        assert_eq!(state.last_usage_touched_ids, vec![id_a, id_b, id_c]);
    }

    #[test]
    fn usage_touch_marks_sync_dirty_by_sync_scope() {
        // Plain text (sync not favorites-only): in sync scope → dirty.
        let (mut state, dirty) = test_state();
        state.settings.sync_favorites_only = false;
        let id = insert_item_at_age(&mut state, 1, false, "text", 10);
        state.reload_items();
        let item = state.db.get_by_id(id).unwrap().unwrap();
        state.touch_item_usage(&item);
        assert!(dirty.load(Ordering::SeqCst));

        // File items are never synced.
        let (mut state2, dirty2) = test_state();
        let file = make_item(2, ContentType::File, false, "file");
        state2.db.upsert(&file).unwrap();
        let file_id = state2
            .db
            .get_by_hash(file.content_hash)
            .unwrap()
            .unwrap()
            .id;
        state2.reload_items();
        let file_item = state2.db.get_by_id(file_id).unwrap().unwrap();
        state2.touch_item_usage(&file_item);
        assert!(!dirty2.load(Ordering::SeqCst));

        // Favorites-only sync: non-favorite stays clean, favorite turns dirty.
        let (mut state3, dirty3) = test_state();
        state3.settings.sync_favorites_only = true;
        let plain = insert_item_at_age(&mut state3, 4, false, "plain", 20);
        state3.reload_items();
        let plain_item = state3.db.get_by_id(plain).unwrap().unwrap();
        state3.touch_item_usage(&plain_item);
        assert!(!dirty3.load(Ordering::SeqCst));
        let fav = insert_item_at_age(&mut state3, 3, true, "fav", 10);
        state3.reload_items();
        let fav_item = state3.db.get_by_id(fav).unwrap().unwrap();
        state3.touch_item_usage(&fav_item);
        assert!(dirty3.load(Ordering::SeqCst));
    }

    #[test]
    fn usage_touch_failure_keeps_memory_unchanged() {
        // DB-level failure atomicity is covered in db.rs; here we verify the
        // in-memory half stays untouched when the database rejects the write.
        let (mut state, dirty) = test_state();
        let id = insert_item_at_age(&mut state, 1, false, "text", 10);
        state.reload_items();
        let before: Vec<i64> = state.items.iter().map(|it| it.id).collect();
        let before_updated = state.items[0].updated_at;

        // Reject the next UPDATE on clipboard_items via a trigger.
        state.db.reject_updated_at_updates_for_test();
        let item = state.db.get_by_id(id).unwrap().unwrap();
        state.touch_item_usage(&item);

        let after: Vec<i64> = state.items.iter().map(|it| it.id).collect();
        assert_eq!(before, after);
        assert_eq!(state.items[0].updated_at, before_updated);
        assert!(!dirty.load(Ordering::SeqCst));
        assert!(state.last_usage_touched_ids.is_empty());
    }
}
