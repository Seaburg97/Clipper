//! Database persistence for clipboard items

use crate::core::cache_cleanup::{
    CleanupSyncScope, ClearClipboardResult, ConfirmedStaleItem, DeleteItemsResult,
    StaleItemCandidate,
};
use crate::core::filters::ClipboardFilters;
use crate::core::html_text::FRAGMENT_MARKER;
use crate::core::types::{ClipboardItem, ContentType, FileData};
use rusqlite::{params, Connection, OptionalExtension, Result as SqlResult};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

/// Statistics returned by [`Database::merge_from`].
#[derive(Debug, Default)]
pub struct MergeStats {
    pub items_added: usize,
    pub items_updated: usize,
}

/// Titlebar filter availability + clearable count, loaded in a single
/// database round trip (previously two EXISTS + two COUNT queries).
#[derive(Debug, Clone, Copy, Default)]
pub struct TitlebarStats {
    pub has_hotkey_items: bool,
    pub has_favorite_items: bool,
    pub clearable_history_count: u32,
}

pub struct Database {
    conn: Connection,
    source_app_cache: RefCell<Option<SourceAppCache>>,
    titlebar_stats_cache: RefCell<Option<TitlebarStatsCache>>,
}

struct SourceAppCache {
    revision: (u64, i64),
    apps: Arc<SourceApps>,
}

/// Cached [`TitlebarStats`] keyed by the [`Database::change_revision`] it was
/// computed from. The aggregate only depends on the table contents, so it can
/// be reused for as long as no write has landed.
struct TitlebarStatsCache {
    revision: (u64, i64),
    stats: TitlebarStats,
}

// Cache misses of [`Database::load_titlebar_stats`], per thread. Test-only so
// the cache test can tell a served-from-cache read from a re-query without
// exposing internals to production callers.
#[cfg(test)]
thread_local! {
    static TITLEBAR_STATS_QUERIES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[derive(Default)]
struct SourceApps {
    names: Vec<String>,
    icons: HashMap<String, std::path::PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrunedClipboardItem {
    pub id: i64,
    pub content_hash: u64,
    pub content_type: ContentType,
    pub is_favorite: bool,
    pub custom_hotkey: String,
    pub file_data: String,
}

const SOURCE_APP_ICON_INLINE_LIMIT: usize = 256 * 1024;
const LIST_FULL_TEXT_LIMIT: usize = 8192;
const LIST_RICH_HTML_LIMIT: usize = 4096;
const LIST_RICH_AUX_LIMIT: usize = 2048;
const LIST_NOTE_LIMIT: usize = 2048;

/// Upper bound for a sane consecutive-missing observation count. Values
/// outside `0..=MAX` (e.g. a corrupt negative i64 cast to u32) are treated
/// as no history at all so they can never satisfy the delete threshold.
const STALE_OBSERVATION_COUNT_MAX: i64 = 1_000;

/// Predicate matching the rows that automatic history maintenance may delete:
/// the retention window, the item limit, and the stale-item cleanup all use
/// it. Favorites, tagged items, noted items, and items with a custom hotkey
/// are user-curated — they neither count toward `max_items` nor expire nor get
/// reclaimed when their source disappears, so curating an item is what makes
/// it permanent.
const MAINTENANCE_DELETABLE_PREDICATE: &str = "meta_type != 'transfer' \
     AND is_favorite = 0 \
     AND custom_hotkey = '' \
     AND note = ''";

/// Predicate selecting the rows a "clear clipboard history" call deletes.
/// Each `include_*` flag turns one protection off instead of deleting that
/// category by default, so favorites, tagged items, and noted items survive
/// unless the user opts in.
const CLEAR_HISTORY_SELECTION_PREDICATE: &str = "meta_type != 'transfer' \
     AND (?1 OR is_favorite = 0) \
     AND (?2 OR note = '')";

fn source_app_icon_cache_key(app_name: &str) -> Option<String> {
    let safe: String = app_name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    (!safe.is_empty()).then_some(format!("icons/{safe}"))
}

fn file_icon_cache_key(file_path: &str, is_dir: bool) -> String {
    let ext_lower = std::path::Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_lowercase())
        .unwrap_or_else(|| "file".to_string());

    if crate::platform::source::extension_has_embedded_icon(&ext_lower) {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        file_path.hash(&mut hasher);
        format!("file_icons/{ext_lower}_{:016x}", hasher.finish())
    } else if is_dir {
        "file_icons/folder".to_string()
    } else {
        format!("file_icons/{ext_lower}")
    }
}

fn item_select_columns() -> String {
    format!(
        "id, content_type, full_text, content_hash, created_at, updated_at, image_path, rich_data, file_data, is_favorite, note, source_app_name, CASE WHEN length(source_app_icon) <= {SOURCE_APP_ICON_INLINE_LIMIT} THEN source_app_icon ELSE '' END, image_width, image_height, size, meta_type, custom_hotkey, custom_hotkey_format, existence_observed_at"
    )
}

fn list_item_select_columns() -> String {
    // Word/WPS/Excel bury `<!--StartFragment-->` behind tens of KB of Office
    // XML, so cutting the html from the front would keep metadata only and the
    // card would render nothing. An overflowing payload whose fragment sits
    // past half the budget is cut from the fragment instead; anything else
    // keeps the document head, which carries the embedded stylesheet.
    // `html_text::preview_html` applies the same rule to the in-memory
    // previews of keyword pages; keep both sides in lockstep.
    let html = "coalesce(json_extract(rich_data, '$.html'), '')";
    // `instr` is 1-based, so `instr - 1` is the character count before the
    // marker and the comparison matches `preview_start_offset`'s `> reserve`
    // exactly. Without the correction a head of exactly half the budget would
    // be anchored in SQL and kept in Rust.
    let html_preview = format!(
        "CASE \
         WHEN length({html}) > {LIST_RICH_HTML_LIMIT} \
              AND instr({html}, '{FRAGMENT_MARKER}') - 1 > {head_reserve} \
         THEN substr({html}, instr({html}, '{FRAGMENT_MARKER}'), {LIST_RICH_HTML_LIMIT}) \
         ELSE substr({html}, 1, {LIST_RICH_HTML_LIMIT}) END",
        head_reserve = LIST_RICH_HTML_LIMIT / 2
    );
    format!(
        "id, content_type, substr(full_text, 1, {LIST_FULL_TEXT_LIMIT}), content_hash, created_at, updated_at, image_path,
         CASE
             WHEN rich_data = '' OR NOT json_valid(rich_data) THEN ''
             ELSE json_object(
                 'has_links', json(CASE json_extract(rich_data, '$.has_links') WHEN 1 THEN 'true' WHEN 0 THEN 'false' ELSE 'null' END),
                 'html', NULLIF({html_preview}, ''),
                 'rtf', NULLIF(substr(coalesce(json_extract(rich_data, '$.rtf'), ''), 1, {LIST_RICH_HTML_LIMIT}), ''),
                 'ocr_text', NULLIF(substr(coalesce(json_extract(rich_data, '$.ocr_text'), ''), 1, {LIST_RICH_AUX_LIMIT}), ''),
                 'qr_text', NULLIF(substr(coalesce(json_extract(rich_data, '$.qr_text'), ''), 1, {LIST_RICH_AUX_LIMIT}), ''),
                 'page_title', NULLIF(substr(coalesce(json_extract(rich_data, '$.page_title'), ''), 1, {LIST_RICH_AUX_LIMIT}), ''),
                 'drive_label', NULLIF(substr(coalesce(json_extract(rich_data, '$.drive_label'), ''), 1, {LIST_RICH_AUX_LIMIT}), ''),
                 'remote_host', NULLIF(substr(coalesce(json_extract(rich_data, '$.remote_host'), ''), 1, {LIST_RICH_AUX_LIMIT}), '')
             )
         END,
         file_data, is_favorite, substr(note, 1, {LIST_NOTE_LIMIT}), source_app_name, CASE WHEN length(source_app_icon) <= {SOURCE_APP_ICON_INLINE_LIMIT} THEN source_app_icon ELSE '' END, image_width, image_height, size, meta_type, custom_hotkey, custom_hotkey_format, existence_observed_at"
    )
}

impl Database {
    /// The actual SQLite file, or None for an in-memory database.
    pub fn file_path(&self) -> Option<&str> {
        self.conn.path()
    }

    pub fn open(path: &str) -> SqlResult<Self> {
        let conn = Connection::open(path)?;
        // Wait up to 5s if the database is locked (e.g. previous process still exiting).
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // --- WAL mode improves concurrency and reduces memory pressure. ---
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA cache_size = -2000;")?;
        let db = Self {
            conn,
            source_app_cache: RefCell::new(None),
            titlebar_stats_cache: RefCell::new(None),
        };
        db.init_schema()?;
        db.prune_oversized_source_icons()?;
        Ok(db)
    }

    /// Connect a background analysis job to an already initialized database.
    /// Never create/migrate a database or scan history for startup cleanup here.
    pub fn open_worker(path: &str) -> SqlResult<Self> {
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "cache_size", -512)?;
        Ok(Self {
            conn,
            source_app_cache: RefCell::new(None),
            titlebar_stats_cache: RefCell::new(None),
        })
    }

    /// Flush WAL to main database file before copy/migration.
    pub fn checkpoint(&self) -> SqlResult<()> {
        self.conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
    }

    /// A file copy requires a complete checkpoint, including its busy status.
    pub fn checkpoint_for_migration(&self) -> SqlResult<()> {
        let busy: i64 = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
        if busy != 0 {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                Some("database checkpoint did not complete".into()),
            ));
        }
        Ok(())
    }

    /// Fold the WAL back into the main file on a background thread.
    ///
    /// `wal_checkpoint(TRUNCATE)` waits for every reader to finish (the
    /// connection's `busy_timeout` bounds the wait) and touches the disk, so
    /// running it on the UI thread turns any concurrent reader — an analysis
    /// worker, the sync service — into a freeze. One user's log showed a 3.3 s
    /// `wm hide`, and the silent-start release runs the same code in the first
    /// seconds after launch. Hiding a window only needs the WAL folded back
    /// eventually, so this opens its own short-lived connection, never blocks
    /// the caller, and logs how long it took.
    ///
    /// Best-effort: a busy database is reported and left for the next attempt.
    pub fn spawn_background_checkpoint(
        db_path: &str,
        reason: &'static str,
        trim_working_set_after: bool,
    ) {
        let path = db_path.to_string();
        std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let result = {
                rusqlite::Connection::open(&path).and_then(|conn| {
                    // Short timeout: a hidden panel never needs the WAL folded
                    // back synchronously, and a long wait here just keeps this
                    // thread (and its memory) alive.
                    conn.busy_timeout(std::time::Duration::from_millis(500))?;
                    let mut statement = conn.prepare("PRAGMA wal_checkpoint(TRUNCATE);")?;
                    // `wal_checkpoint` reports contention in a result row
                    // (busy, log, checkpointed) instead of failing the call.
                    let (busy, log_frames, checkpointed): (i64, i64, i64) =
                        statement.query_row([], |row| {
                            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                        })?;
                    if busy != 0 {
                        log::info!(
                            "db checkpoint busy reason={reason} (readers active; log={log_frames} checkpointed={checkpointed})"
                        );
                    }
                    Ok(())
                })
            };
            let elapsed = started.elapsed().as_millis();
            match result {
                Ok(()) => log::info!("db checkpoint done reason={reason} ms={elapsed}"),
                Err(error) => {
                    log::warn!("db checkpoint failed reason={reason} ms={elapsed} err={error}")
                }
            }
            if trim_working_set_after { crate::platform::util::request_working_set_trim(); }
        });
    }

    fn init_schema(&self) -> SqlResult<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS clipboard_items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                content_type TEXT NOT NULL DEFAULT 'text',
                full_text TEXT NOT NULL,
                content_hash INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                image_path TEXT NOT NULL DEFAULT '',
                rich_data TEXT NOT NULL DEFAULT '',
                file_data TEXT NOT NULL DEFAULT '',
                is_favorite INTEGER NOT NULL DEFAULT 0,
                note TEXT NOT NULL DEFAULT '',
                source_app_name TEXT NOT NULL DEFAULT '',
                source_app_icon TEXT NOT NULL DEFAULT '',
                image_width INTEGER NOT NULL DEFAULT 0,
                image_height INTEGER NOT NULL DEFAULT 0,
                size INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_hash ON clipboard_items(content_hash);
            CREATE INDEX IF NOT EXISTS idx_updated ON clipboard_items(updated_at DESC);
            CREATE INDEX IF NOT EXISTS idx_created ON clipboard_items(created_at DESC);
            CREATE INDEX IF NOT EXISTS idx_content_type ON clipboard_items(content_type);
            CREATE INDEX IF NOT EXISTS idx_is_favorite ON clipboard_items(is_favorite);",
        )?;
        // Tombstone tables for sync deletion propagation
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS deleted_items (
                content_hash INTEGER NOT NULL,
                deleted_at TEXT NOT NULL,
                device_name TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_del_items_hash ON deleted_items(content_hash);
            CREATE INDEX IF NOT EXISTS idx_del_items_at ON deleted_items(deleted_at);
            CREATE TABLE IF NOT EXISTS unfavorited_items (
                content_hash INTEGER NOT NULL,
                unfavorited_at TEXT NOT NULL,
                device_name TEXT NOT NULL DEFAULT ''
            );
            CREATE INDEX IF NOT EXISTS idx_uf_items_hash ON unfavorited_items(content_hash);
            CREATE INDEX IF NOT EXISTS idx_uf_items_at ON unfavorited_items(unfavorited_at);",
        )?;

        // Local-only stale-item observation state (never synced).
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS stale_item_observations (
                item_id INTEGER PRIMARY KEY REFERENCES clipboard_items(id) ON DELETE CASCADE,
                content_hash INTEGER NOT NULL,
                item_updated_at TEXT NOT NULL,
                first_missing_at TEXT NOT NULL DEFAULT '',
                last_checked_at TEXT NOT NULL DEFAULT '',
                consecutive_missing_count INTEGER NOT NULL DEFAULT 0,
                last_status TEXT NOT NULL DEFAULT '',
                last_reason TEXT NOT NULL DEFAULT ''
            );",
        )?;

        crate::core::migration::run_db_migrations(&self.conn)?;
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_source_app ON clipboard_items(source_app_name);
             CREATE INDEX IF NOT EXISTS idx_prunable_items
             ON clipboard_items(id, meta_type, is_favorite, custom_hotkey, note)
             WHERE meta_type != 'transfer' AND is_favorite = 0
               AND custom_hotkey = '' AND note = '';",
        )?;
        Ok(())
    }

    fn prune_oversized_source_icons(&self) -> SqlResult<()> {
        let changed = self.conn.execute(
            "UPDATE clipboard_items SET source_app_icon = ''
             WHERE length(source_app_icon) > ?1",
            params![SOURCE_APP_ICON_INLINE_LIMIT as i64],
        )?;
        if changed > 0 {
            log::info!("Cleared {changed} oversized source app icon(s)");
        }
        Ok(())
    }

    pub fn upsert(&self, item: &ClipboardItem) -> SqlResult<()> {
        // A local clipboard capture always ends any sync-pending state: the
        // item now exists locally with a real captured path. (Sync merge uses
        // insert_sync_item_raw / update_sync_item instead and is unaffected.)
        let changed = self.conn.execute(
            "UPDATE clipboard_items SET updated_at = ?1, full_text = ?12, content_type = ?3, image_path = ?4, rich_data = ?5, file_data = ?6, image_width = ?7, image_height = ?8, size = ?9, meta_type = ?10, existence_observed_at = CASE WHEN ?11 = '' THEN existence_observed_at ELSE ?11 END, sync_pending = 0 WHERE content_hash = ?2",
            params![item.updated_at.to_rfc3339(), item.content_hash as i64, item.content_type.as_str(), item.image_path, item.rich_data, item.file_data, item.image_width as i64, item.image_height as i64, item.size, item.meta_type, item.existence_observed_at, item.full_text],
        )?;
        if changed == 0 {
            self.conn.execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, image_path, rich_data, file_data, source_app_name, source_app_icon, image_width, image_height, size, meta_type, existence_observed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                params![
                    item.content_type.as_str(),
                    item.full_text,
                    item.content_hash as i64,
                    item.created_at.to_rfc3339(),
                    item.updated_at.to_rfc3339(),
                    item.image_path,
                    item.rich_data,
                    item.file_data,
                    item.source_app_name,
                    item.source_app_icon,
                    item.image_width as i64,
                    item.image_height as i64,
                    item.size,
                    item.meta_type,
                    item.existence_observed_at,
                ],
            )?;
        }
        Ok(())
    }

    pub fn update_link_detection(&self, item: &ClipboardItem, has_links: bool) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE clipboard_items SET rich_data = json_set(CASE WHEN json_valid(rich_data) THEN rich_data ELSE '{}' END, '$.has_links', json(?1)) WHERE id = ?2 AND content_hash = ?3 AND full_text = ?4 AND rich_data = ?5",
            params![if has_links { "true" } else { "false" }, item.id, item.content_hash as i64, item.full_text, item.rich_data],
        )?;
        Ok(())
    }

    /// Update only the rich_data column for a given item.
    pub fn update_rich_data(&self, id: i64, rich_data: &str) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE clipboard_items SET rich_data = ?1, updated_at = ?2 WHERE id = ?3",
            params![rich_data, chrono::Utc::now().to_rfc3339(), id],
        )?;
        Ok(())
    }

    /// Whitelist allowed sort columns to prevent SQL injection through `order_by`.
    /// Falls back to `updated_at` for unknown values and logs a warning.
    fn validate_order_by(order_by: &str) -> &str {
        const ALLOWED: &[&str] = &[
            "created_at",
            "updated_at",
            "content_type",
            "is_favorite",
            "image_width",
            "image_height",
            "size",
        ];
        if ALLOWED.contains(&order_by) {
            order_by
        } else {
            log::warn!("[db] unexpected order_by value {order_by:?}, falling back to updated_at");
            "updated_at"
        }
    }

    /// Revision of this connection's view of the database contents.
    ///
    /// Any write through this connection bumps `total_changes()`; a commit from
    /// another connection (sync, cleanup, imports) bumps `PRAGMA data_version`.
    /// Reads bump neither. Values derived purely from table contents can
    /// therefore be cached for as long as this pair is unchanged — and only
    /// for that long, since every path that can change the contents moves it.
    fn change_revision(&self) -> SqlResult<(u64, i64)> {
        Ok((
            self.conn.total_changes(),
            self.conn
                .pragma_query_value(None, "data_version", |row| row.get(0))?,
        ))
    }

    fn source_apps(&self) -> SqlResult<Arc<SourceApps>> {
        let revision = self.change_revision()?;
        if let Some(cache) = self.source_app_cache.borrow().as_ref() {
            if cache.revision == revision {
                return Ok(cache.apps.clone());
            }
        }
        let mut statement = self.conn.prepare(
            "SELECT app.source_app_name, COALESCE((
                 SELECT icon.source_app_icon FROM clipboard_items AS icon
                 WHERE icon.source_app_name = app.source_app_name
                   AND length(icon.source_app_icon) BETWEEN 1 AND ?1
                 ORDER BY icon.id DESC LIMIT 1
             ), '')
             FROM clipboard_items AS app WHERE trim(app.source_app_name) <> ''
             GROUP BY app.source_app_name
             ORDER BY COUNT(*) DESC, app.source_app_name COLLATE NOCASE, app.source_app_name",
        )?;
        let rows = statement.query_map([SOURCE_APP_ICON_INLINE_LIMIT as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut apps = SourceApps::default();
        for row in rows {
            let (name, icon) = row?;
            if let Some(path) = crate::core::paths::cache_app_icon(&name, &icon) {
                apps.icons.insert(name.clone(), path);
            }
            apps.names.push(name);
        }
        let apps = Arc::new(apps);
        *self.source_app_cache.borrow_mut() = Some(SourceAppCache {
            revision,
            apps: apps.clone(),
        });
        Ok(apps)
    }

    /// Source choices are independent of active filters and list paging.
    pub fn source_app_icon_paths(&self) -> SqlResult<HashMap<String, std::path::PathBuf>> {
        Ok(self.source_apps()?.icons.clone())
    }

    pub fn source_app_names(&self) -> SqlResult<Vec<String>> {
        Ok(self.source_apps()?.names.clone())
    }

    /// Load items with unified AND filters and a validated sort column.
    pub fn load_filtered(
        &self,
        filters: &ClipboardFilters,
        limit: usize,
        order_by: &str,
    ) -> SqlResult<Vec<ClipboardItem>> {
        self.load_filtered_inner(filters, Some(limit), order_by)
    }

    pub fn load_filtered_list(
        &self,
        filters: &ClipboardFilters,
        limit: usize,
        order_by: &str,
    ) -> SqlResult<Vec<ClipboardItem>> {
        self.load_filtered_list_page(filters, limit, 0, order_by)
    }

    fn load_filtered_inner(
        &self,
        filters: &ClipboardFilters,
        limit: Option<usize>,
        order_by: &str,
    ) -> SqlResult<Vec<ClipboardItem>> {
        self.load_filtered_inner_with_columns(filters, limit, order_by, &item_select_columns())
    }

    fn load_filtered_inner_with_columns(
        &self,
        filters: &ClipboardFilters,
        limit: Option<usize>,
        order_by: &str,
        columns: &str,
    ) -> SqlResult<Vec<ClipboardItem>> {
        let order_col = Self::validate_order_by(order_by);
        let (where_clause, mut filter_params) = filters.db_where();
        let limit_clause = if limit.is_some() { " LIMIT ?" } else { "" };
        let query = format!(
            "SELECT {columns}
             FROM clipboard_items {} ORDER BY {} DESC{}",
            where_clause, order_col, limit_clause
        );
        if let Some(limit) = limit {
            filter_params.push((limit as i64).into());
        }
        let mut stmt = self.conn.prepare(&query)?;
        let items = stmt.query_map(rusqlite::params_from_iter(filter_params), row_to_item)?;
        items.collect()
    }

    /// Lightweight history rows, with the same deterministic order on every page.
    pub fn load_filtered_list_page(&self, filters: &ClipboardFilters, limit: usize,
        offset: usize, order_by: &str) -> SqlResult<Vec<ClipboardItem>> {
        self.load_filtered_page_with_columns(filters, limit, offset, order_by, &list_item_select_columns())
    }

    /// Detect writes from both this connection and background connections.
    pub fn data_revision(&self) -> SqlResult<(i64, u64)> {
        let version = self.conn.query_row("PRAGMA data_version", [], |row| row.get(0))?;
        Ok((version, self.conn.total_changes()))
    }

    pub fn load_filtered_page(&self, filters: &ClipboardFilters, limit: usize,
        offset: usize, order_by: &str) -> SqlResult<Vec<ClipboardItem>> {
        self.load_filtered_page_with_columns(filters, limit, offset, order_by, &item_select_columns())
    }

    fn load_filtered_page_with_columns(&self, filters: &ClipboardFilters, limit: usize,
        offset: usize, order_by: &str, columns: &str) -> SqlResult<Vec<ClipboardItem>> {
        let order_col = Self::validate_order_by(order_by);
        let (where_clause, mut params) = filters.db_where();
        let sql = format!("SELECT {columns} FROM clipboard_items {where_clause} ORDER BY {order_col} DESC, id ASC LIMIT ? OFFSET ?");
        params.push((limit as i64).into());
        params.push((offset as i64).into());
        let mut statement = self.conn.prepare(&sql)?;
        let rows = statement.query_map(rusqlite::params_from_iter(params), row_to_item)?;
        rows.collect()
    }

    pub fn get_by_id(&self, id: i64) -> SqlResult<Option<ClipboardItem>> {
        let query = format!(
            "SELECT {} FROM clipboard_items WHERE id = ?1",
            item_select_columns()
        );
        let mut stmt = self.conn.prepare(&query)?;
        let mut rows = stmt.query(params![id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_item(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn get_by_hash(&self, hash: u64) -> SqlResult<Option<ClipboardItem>> {
        let query = format!(
            "SELECT {} FROM clipboard_items WHERE content_hash = ?1",
            item_select_columns()
        );
        let mut stmt = self.conn.prepare(&query)?;
        let mut rows = stmt.query(params![hash as i64])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row_to_item(row)?))
        } else {
            Ok(None)
        }
    }

    pub fn toggle_favorite(&self, id: i64) -> SqlResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE clipboard_items SET is_favorite = CASE WHEN is_favorite = 0 THEN 1 ELSE 0 END, updated_at = ?2 WHERE id = ?1",
            params![id, now],
        )?;
        Ok(())
    }

    /// Set favorite status explicitly (used in sync merge).
    pub fn set_favorite(&self, id: i64, value: bool) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE clipboard_items SET is_favorite = ?2 WHERE id = ?1",
            params![id, value as i32],
        )?;
        Ok(())
    }

    pub fn delete_item(&self, id: i64) -> SqlResult<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM stale_item_observations WHERE item_id = ?1",
            params![id],
        )?;
        tx.execute("DELETE FROM clipboard_items WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(())
    }

    pub fn update_note(&self, id: i64, note: &str) -> SqlResult<()> {
        let now = chrono::Utc::now().to_rfc3339();
        self.conn.execute(
            "UPDATE clipboard_items SET note = ?1, updated_at = ?2 WHERE id = ?3",
            params![note, now, id],
        )?;
        Ok(())
    }

    /// Apply background metadata without overwriting remarks edited meanwhile
    /// or restoring an entry that was deleted/unfavorited during the request.
    pub fn fill_favorite_title(&self, hash: u64, title: &str) -> SqlResult<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let existing: Option<(i64, String, String)> = tx.query_row(
            "SELECT id, note, rich_data FROM clipboard_items WHERE content_hash = ?1 AND is_favorite = 1",
            params![hash as i64], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let Some((id, mut note, rich_data)) = existing else {
            return Ok(false);
        };
        let mut rich = crate::core::types::RichData::from_json(&rich_data);
        let missing_note = note.is_empty();
        let missing_title = rich.page_title.as_deref().is_none_or(str::is_empty);
        if !missing_note && !missing_title {
            return Ok(false);
        }
        if missing_note {
            note = title.to_string();
        }
        if missing_title {
            rich.page_title = Some(title.to_string());
        }
        tx.execute(
            "UPDATE clipboard_items SET note = ?1, rich_data = ?2, updated_at = ?3 WHERE id = ?4",
            params![note, rich.to_json(), chrono::Utc::now().to_rfc3339(), id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn set_item_hotkey(&self, id: i64, hotkey: &str, format: &str) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE clipboard_items SET custom_hotkey = ?1, custom_hotkey_format = ?2 WHERE id = ?3",
            params![hotkey, format, id],
        )?;
        Ok(())
    }

    pub fn clear_item_hotkey(&self, id: i64) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE clipboard_items SET custom_hotkey = '', custom_hotkey_format = '' WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    /// Titlebar filter availability + the clearable history count, both derived
    /// from the whole `clipboard_items` table.
    ///
    /// Cached on [`Self::change_revision`]: the result is a pure function of the
    /// table contents, and every way the contents can change moves that key
    /// (writes through this connection bump `total_changes`, commits from other
    /// connections bump `data_version`; reads move neither). `AppState` calls
    /// this from `reload_items()` — i.e. on every keystroke while a keyword is
    /// active — so without the cache each keystroke paid a whole-table
    /// `COUNT`/`MAX` scan.
    pub fn load_titlebar_stats(&self) -> SqlResult<TitlebarStats> {
        let revision = self.change_revision()?;
        if let Some(cache) = self.titlebar_stats_cache.borrow().as_ref() {
            if cache.revision == revision {
                return Ok(cache.stats);
            }
        }
        // Counted so the cache test can prove a cache hit skipped the query.
        #[cfg(test)]
        TITLEBAR_STATS_QUERIES.with(|count| count.set(count.get() + 1));
        let stats = self.conn.query_row(
            "SELECT
                COALESCE(MAX(custom_hotkey <> ''), 0),
                COALESCE(MAX(is_favorite = 1), 0),
                COUNT(CASE WHEN meta_type != 'transfer' THEN 1 END)
             FROM clipboard_items",
            [],
            |row| {
                Ok(TitlebarStats {
                    has_hotkey_items: row.get::<_, i64>(0)? != 0,
                    has_favorite_items: row.get::<_, i64>(1)? != 0,
                    clearable_history_count: row.get::<_, i64>(2)? as u32,
                })
            },
        )?;
        *self.titlebar_stats_cache.borrow_mut() = Some(TitlebarStatsCache { revision, stats });
        Ok(stats)
    }

    /// Number of non-transfer rows `clear_clipboard_history` would delete for
    /// the given include flags.
    pub fn count_clearable_history(
        &self,
        include_favorites: bool,
        include_noted: bool,
    ) -> SqlResult<u32> {
        self.conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM clipboard_items WHERE {CLEAR_HISTORY_SELECTION_PREDICATE}"
            ),
            params![include_favorites, include_noted],
            |row| row.get::<_, i64>(0).map(|count| count as u32),
        )
    }

    pub fn get_all_custom_item_hotkeys(&self) -> SqlResult<Vec<(i64, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, custom_hotkey FROM clipboard_items
             WHERE custom_hotkey <> ''
             ORDER BY updated_at DESC",
        )?;
        let hotkeys = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect();
        hotkeys
    }

    pub fn update_content_with_rich_data(
        &self,
        id: i64,
        text: &str,
        content_type: &str,
        meta_type: &str,
        rich_data: &str,
    ) -> SqlResult<bool> {
        let hash = {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            std::hash::Hash::hash(&text, &mut hasher);
            std::hash::Hasher::finish(&hasher)
        };
        let now = chrono::Utc::now().to_rfc3339();
        let size = text.chars().count() as i64;
        let updated = self.conn.execute(
            "UPDATE clipboard_items SET full_text = ?1, content_hash = ?2, content_type = ?3, updated_at = ?4, rich_data = ?5, image_path = '', file_data = '', image_width = 0, image_height = 0, size = ?6, meta_type = ?7 WHERE id = ?8",
            params![text, hash as i64, content_type, now, rich_data, size, meta_type, id],
        )?;
        Ok(updated > 0)
    }

    // --- ── Sync helpers ── ---

    /// Get all items (excluding image and file types) with tags for sync snapshot.
    pub fn get_all_sync_items(&self, include_images: bool) -> SqlResult<Vec<ClipboardItem>> {
        let exclude = if include_images {
            "'file'"
        } else {
            "'image', 'file'"
        };
        let query = format!(
            "SELECT {}
             FROM clipboard_items
             WHERE content_type NOT IN ({exclude})
             ORDER BY updated_at DESC",
            item_select_columns()
        );
        let mut stmt = self.conn.prepare(&query)?;
        let items: Vec<ClipboardItem> = stmt
            .query_map([], row_to_item)?
            .collect::<SqlResult<Vec<_>>>()?;

        Ok(items)
    }

    /// Insert a full item row (used during sync merge for new remote items).
    /// Normalizes legacy content_type strings from old peers.
    pub fn insert_sync_item_raw(&self, item: &crate::core::sync::SyncItem) -> SqlResult<i64> {
        let created_at: chrono::DateTime<chrono::Utc> = item
            .created_at
            .parse()
            .unwrap_or_else(|_| chrono::Utc::now());
        let updated_at: chrono::DateTime<chrono::Utc> = item
            .updated_at
            .parse()
            .unwrap_or_else(|_| chrono::Utc::now());

        // Normalize legacy content_type from old peers (link/path/color → plain_text).
        let (content_type, meta_type) = match item.content_type.as_str() {
            "link" => (
                "plain_text",
                if item.meta_type.is_empty() {
                    "link"
                } else {
                    item.meta_type.as_str()
                },
            ),
            "path" => (
                "plain_text",
                if item.meta_type.is_empty() {
                    "path"
                } else {
                    item.meta_type.as_str()
                },
            ),
            "color" => (
                "plain_text",
                if item.meta_type.is_empty() {
                    "color"
                } else {
                    item.meta_type.as_str()
                },
            ),
            _ => (item.content_type.as_str(), item.meta_type.as_str()),
        };

        let is_image = content_type == "image";
        let image_path = if is_image && !item.image_blob.is_empty() {
            crate::core::paths::images_dir()
                .join(&item.image_blob)
                .to_string_lossy()
                .to_string()
        } else if is_image {
            // Fallback: use hash-based filename
            crate::core::paths::images_dir()
                .join(format!("{:016x}.png", item.content_hash))
                .to_string_lossy()
                .to_string()
        } else {
            String::new()
        };

        self.conn.execute(
            "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at,
             rich_data, is_favorite, note, source_app_name, size, meta_type,
             image_path, image_width, image_height, file_data, sync_pending)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
            rusqlite::params![
                content_type,
                item.full_text,
                item.content_hash as i64,
                created_at.to_rfc3339(),
                updated_at.to_rfc3339(),
                item.rich_data,
                item.is_favorite as i32,
                item.note,
                "", // source_app_name not in sync payload
                item.size,
                meta_type,
                image_path,
                item.image_width,
                item.image_height,
                "", // file_data — not synced yet
                is_image as i32, // sync-owned image: blob may not be downloaded yet
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Update an item's fields from a newer remote version (sync merge).
    pub fn update_sync_item(&self, id: i64, item: &crate::core::sync::SyncItem) -> SqlResult<()> {
        let is_image = item.content_type == "image";
        let image_path = if is_image && !item.image_blob.is_empty() {
            crate::core::paths::images_dir()
                .join(&item.image_blob)
                .to_string_lossy()
                .to_string()
        } else if is_image {
            crate::core::paths::images_dir()
                .join(format!("{:016x}.png", item.content_hash))
                .to_string_lossy()
                .to_string()
        } else {
            String::new()
        };

        self.conn.execute(
            "UPDATE clipboard_items SET full_text = ?1, content_type = ?2, updated_at = ?3,
             rich_data = ?4, is_favorite = ?5, note = ?6, size = ?7, meta_type = ?8,
             image_path = ?9, image_width = ?10, image_height = ?11,
             sync_pending = CASE WHEN ?13 = 'image' THEN 1 ELSE sync_pending END
             WHERE id = ?12",
            rusqlite::params![
                item.full_text,
                item.content_type,
                item.updated_at,
                item.rich_data,
                item.is_favorite as i32,
                item.note,
                item.size,
                item.meta_type,
                image_path,
                item.image_width,
                item.image_height,
                id,
                item.content_type,
            ],
        )?;
        Ok(())
    }

    /// Bump updated_at for multiple items in one transaction, executing
    /// bounded `UPDATE ... WHERE id IN (...)` statements of at most 500 IDs
    /// each. Returns the number of affected rows; an empty id list is a
    /// no-op. The caller supplies the timestamp so the in-memory refresh
    /// stays consistent with the database.
    pub fn touch_items(&self, item_ids: &[i64], now: &str) -> SqlResult<usize> {
        if item_ids.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.unchecked_transaction()?;
        let mut affected = 0usize;
        for chunk in item_ids.chunks(500) {
            let placeholders: Vec<String> = chunk.iter().map(|_| "?".to_string()).collect();
            let sql = format!(
                "UPDATE clipboard_items SET updated_at = ?1 WHERE id IN ({})",
                placeholders.join(",")
            );
            let mut params: Vec<rusqlite::types::Value> =
                vec![rusqlite::types::Value::Text(now.to_string())];
            params.extend(chunk.iter().map(|&id| id.into()));
            affected += tx.execute(&sql, rusqlite::params_from_iter(params))?;
        }
        tx.commit()?;
        Ok(affected)
    }

    /// Test-only hook: reject `UPDATE clipboard_items SET updated_at` so the
    /// usage-touch failure path can be exercised. The trigger is permanent
    /// for this connection (tests use in-memory databases).
    #[cfg(test)]
    pub fn reject_updated_at_updates_for_test(&self) {
        self.conn
            .execute_batch(
                "CREATE TRIGGER reject_touch_for_test BEFORE UPDATE OF updated_at ON clipboard_items \
                 BEGIN SELECT RAISE(ABORT, 'reject'); END;",
            )
            .unwrap();
    }

    /// Set updated_at to an explicit value (used after sync merge to preserve
    /// remote timestamp when tag re-application has bumped it to now).
    pub fn set_item_updated_at(&self, item_id: i64, timestamp: &str) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE clipboard_items SET updated_at = ?1 WHERE id = ?2",
            rusqlite::params![timestamp, item_id],
        )?;
        Ok(())
    }

    // --- ── Transfer station queries ── ---

    /// Get all clipboard items with `meta_type = "transfer"`.
    pub fn get_transfer_items(&self) -> SqlResult<Vec<ClipboardItem>> {
        let query = format!(
            "SELECT {} FROM clipboard_items WHERE content_type = 'file' AND meta_type = 'transfer' ORDER BY updated_at DESC",
            item_select_columns()
        );
        let mut stmt = self.conn.prepare(&query)?;
        let items: Vec<ClipboardItem> = stmt
            .query_map([], row_to_item)?
            .collect::<SqlResult<Vec<_>>>()?;
        Ok(items)
    }

    /// Get ordinary file entries whose transfer marker is derived from the
    /// current remote manifest. Transfer backing records are excluded.
    pub fn get_original_file_items(&self) -> SqlResult<Vec<ClipboardItem>> {
        let query = format!(
            "SELECT {} FROM clipboard_items WHERE content_type = 'file' AND meta_type != 'transfer' ORDER BY updated_at DESC",
            item_select_columns()
        );
        let mut stmt = self.conn.prepare(&query)?;
        let items = stmt
            .query_map([], row_to_item)?
            .collect::<SqlResult<Vec<_>>>()?;
        Ok(items)
    }

    /// Store a transfer hash derived by comparing local file contents with the
    /// current manifest. This value is a local cache, not upload state.
    pub fn set_derived_file_transfer_hash(
        &self,
        item_id: i64,
        remote_hash: Option<&str>,
    ) -> SqlResult<bool> {
        let remote_hash = remote_hash.unwrap_or_default();
        let changed = self.conn.execute(
            "UPDATE clipboard_items
             SET file_data = json_set(file_data, '$.remote_hash', ?1)
             WHERE id = ?2
               AND content_type = 'file'
               AND meta_type != 'transfer'
               AND json_valid(file_data)
               AND COALESCE(json_extract(file_data, '$.remote_hash'), '') != ?1",
            params![remote_hash, item_id],
        )?;
        Ok(changed > 0)
    }

    /// Update the local path of an ordinary file row after its transfer blob
    /// has been downloaded again. Identity and user metadata stay on the
    /// original row; only the local file projection is refreshed.
    pub fn restore_original_transfer_file(
        &self,
        item_id: i64,
        file_data: &str,
        size: i64,
    ) -> SqlResult<bool> {
        let changed = self.conn.execute(
            "UPDATE clipboard_items
             SET file_data = ?1, size = ?2, updated_at = ?3,
                 existence_observed_at = '', sync_pending = 0
             WHERE id = ?4 AND content_type = 'file' AND meta_type != 'transfer'",
            params![file_data, size, chrono::Utc::now().to_rfc3339(), item_id],
        )?;
        Ok(changed > 0)
    }

    /// Insert or refresh the hidden local backing row for a transfer entry.
    /// This is deliberately keyed by `remote_hash`, not `content_hash`: an
    /// ordinary history row may represent the same bytes and must not be
    /// converted into a transfer backing row by the generic upsert path.
    pub fn upsert_transfer_backing(&self, item: &ClipboardItem) -> SqlResult<()> {
        let remote_hash = FileData::from_json(&item.file_data).remote_hash;
        let changed = self.conn.execute(
            "UPDATE clipboard_items
             SET updated_at = ?1, full_text = ?2, content_hash = ?3,
                 file_data = ?4, size = ?5, existence_observed_at = '',
                 sync_pending = 0
             WHERE content_type = 'file' AND meta_type = 'transfer'
               AND json_valid(file_data)
               AND json_extract(file_data, '$.remote_hash') = ?6",
            params![
                item.updated_at.to_rfc3339(),
                item.full_text,
                item.content_hash as i64,
                item.file_data,
                item.size,
                remote_hash
            ],
        )?;
        if changed == 0 {
            self.conn.execute(
                "INSERT INTO clipboard_items
                 (content_type, full_text, content_hash, created_at, updated_at,
                  image_path, rich_data, file_data, source_app_name,
                  source_app_icon, image_width, image_height, size, meta_type,
                  existence_observed_at)
                 VALUES ('file', ?1, ?2, ?3, ?4, '', '', ?5, '', '', 0, 0,
                         ?6, 'transfer', '')",
                params![
                    item.full_text,
                    item.content_hash as i64,
                    item.created_at.to_rfc3339(),
                    item.updated_at.to_rfc3339(),
                    item.file_data,
                    item.size
                ],
            )?;
        }
        Ok(())
    }

    /// Delete a transfer item by its remote_hash (stored in file_data JSON).
    /// Returns true if an item was deleted.
    pub fn delete_transfer_by_hash(&self, remote_hash: &str) -> SqlResult<bool> {
        let mut stmt = self.conn.prepare(
            "DELETE FROM clipboard_items
             WHERE content_type = 'file'
               AND meta_type = 'transfer'
               AND json_valid(file_data)
               AND json_extract(file_data, '$.remote_hash') = ?1",
        )?;
        let deleted = stmt.execute(rusqlite::params![remote_hash])?;
        Ok(deleted > 0)
    }

    /// Convert a downloaded transfer backing row into an ordinary local file row.
    pub fn detach_transfer_item(
        &self,
        item_id: i64,
        content_hash: u64,
        file_data: &str,
    ) -> SqlResult<bool> {
        let ordinary_row_exists: bool = self.conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM clipboard_items
                 WHERE id != ?1 AND content_type = 'file' AND meta_type != 'transfer'
                   AND content_hash = ?2
             )",
            params![item_id, content_hash as i64],
            |row| row.get(0),
        )?;
        if ordinary_row_exists {
            let deleted = self.conn.execute(
                "DELETE FROM clipboard_items WHERE id = ?1 AND meta_type = 'transfer'",
                params![item_id],
            )?;
            return Ok(deleted > 0);
        }
        let changed = self.conn.execute(
            "UPDATE clipboard_items
             SET content_hash = ?1, file_data = ?2, meta_type = '', updated_at = ?3
             WHERE id = ?4 AND content_type = 'file' AND meta_type = 'transfer'",
            params![
                content_hash as i64,
                file_data,
                chrono::Utc::now().to_rfc3339(),
                item_id
            ],
        )?;
        Ok(changed > 0)
    }

    // --- ── Tombstone operations ── ---

    /// Record a deleted item tombstone for sync propagation.
    pub fn record_item_deletion(
        &self,
        content_hash: u64,
        deleted_at: &str,
        device_name: &str,
    ) -> SqlResult<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO deleted_items (content_hash, deleted_at, device_name) VALUES (?1, ?2, ?3)",
            params![content_hash as i64, deleted_at, device_name],
        )?;
        Ok(())
    }

    /// Get item tombstones newer than N days for sync snapshot.
    pub fn get_deleted_items_recent(&self, days: i64) -> SqlResult<Vec<(u64, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT content_hash, deleted_at, device_name FROM deleted_items WHERE deleted_at >= strftime('%Y-%m-%dT%H:%M:%S', 'now', ?1)",
        )?;
        let rows = stmt.query_map(params![format!("-{days} days")], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get(1)?, row.get(2)?))
        })?;
        rows.collect()
    }

    /// Collect all image content hashes currently referenced in the database.
    pub fn get_all_image_hashes(&self) -> SqlResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT content_hash FROM clipboard_items
             WHERE content_type = 'image' AND image_path != ''",
        )?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        Ok(rows
            .flatten()
            .map(|hash| format!("{:016x}", hash as u64))
            .collect())
    }

    /// Update image_path for an item identified by content_hash.
    /// Used after a synced image blob has been confirmed present/downloaded:
    /// clears the sync-pending flag so the image returns to normal managed
    /// cleanup rules (design §9.5).
    pub fn set_item_image_path(&self, content_hash: u64, image_path: &str) -> SqlResult<()> {
        self.conn.execute(
            "UPDATE clipboard_items SET image_path = ?1, sync_pending = 0 WHERE content_hash = ?2",
            rusqlite::params![image_path, content_hash as i64],
        )?;
        Ok(())
    }

    /// Test-only helper: total number of clipboard item rows.
    #[cfg(test)]
    pub(crate) fn count_all_items_for_test(&self) -> i64 {
        self.conn
            .query_row("SELECT COUNT(*) FROM clipboard_items", [], |row| row.get(0))
            .unwrap_or(0)
    }

    /// Test-only helper: run an arbitrary SQL batch (e.g. trigger setup).
    #[cfg(test)]
    pub(crate) fn execute_batch_for_test(&self, sql: &str) -> rusqlite::Result<()> {
        self.conn.execute_batch(sql)
    }

    /// Collect icon cache filenames referenced by any clipboard item.
    ///
    /// Returns filenames (not full paths) for:
    /// - Source app icons: `{safe_name}.png` in the `icons/` directory.
    /// - File icons: per-file keys (`exe_<hash>.png`) and extension keys
    ///   (`pdf.png`) in the `file_icons/` directory; `folder.png` for dirs.
    /// - Favicons: `favicon_{domain}.png` in the `icons/` directory.
    pub fn get_all_referenced_icon_keys(&self) -> SqlResult<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT source_app_name, file_data, full_text, meta_type
             FROM clipboard_items
             WHERE source_app_name != ''
                OR file_data != ''
                OR (content_type = 'plain_text' AND meta_type = 'link')",
        )?;

        #[allow(clippy::type_complexity)]
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?, // source_app_name
                row.get::<_, String>(1)?, // file_data
                row.get::<_, String>(2)?, // full_text
                row.get::<_, String>(3)?, // meta_type
            ))
        })?;

        let mut keys = Vec::new();

        for row in rows.flatten() {
            let (app_name, file_data, full_text, meta_type) = row;

            // --- source app icon ---
            if let Some(key) = source_app_icon_cache_key(&app_name) {
                keys.push(key);
            }

            // --- file icon(s) ---
            if !file_data.is_empty() {
                if let Ok(fd) = serde_json::from_str::<crate::core::types::FileData>(&file_data) {
                    for fi in &fd.files {
                        keys.push(file_icon_cache_key(&fi.path, fi.is_dir));
                    }
                }
            }

            // --- favicon for link items ---
            if meta_type == "link" && !full_text.is_empty() {
                let domain = crate::core::types::url_to_domain(&full_text);
                if !domain.is_empty() {
                    // Match sanitize_domain in favicon.rs: strip port, allow
                    // only [a-zA-Z0-9._-].
                    let safe: String = domain
                        .split(':')
                        .next()
                        .unwrap_or(&domain)
                        .chars()
                        .map(|c| {
                            if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    keys.push(format!("icons/favicon_{safe}"));
                }
            }
        }

        Ok(keys)
    }

    /// Internal helper: delete clipboard_items in chunks.
    /// Uses a transaction so the delete is atomic. Caller must ensure `ids` are valid.
    fn delete_items_in_chunks(&self, ids: &[i64]) -> SqlResult<()> {
        if ids.is_empty() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        for chunk in ids.chunks(500) {
            let placeholders: Vec<String> = chunk.iter().map(|_| "?".to_string()).collect();
            let ph = placeholders.join(",");
            let params: Vec<rusqlite::types::Value> = chunk.iter().map(|&id| (id).into()).collect();
            tx.execute(
                &format!(
                    "DELETE FROM stale_item_observations WHERE item_id IN ({})",
                    ph
                ),
                rusqlite::params_from_iter(params.iter()),
            )?;

            tx.execute(
                &format!("DELETE FROM clipboard_items WHERE id IN ({})", ph),
                rusqlite::params_from_iter(params.iter()),
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Prune oldest disposable items while their count exceeds max_items.
    /// Returns the ids of deleted items. max_items == 0 means unlimited.
    ///
    /// Only rows matching `MAINTENANCE_DELETABLE_PREDICATE` are counted and
    /// deleted; favorites and noted items, and items with a custom
    /// hotkey are kept on top of the limit.
    pub fn prune_items_over_limit(&self, max_items: u32) -> SqlResult<Vec<i64>> {
        self.prune_items_over_limit_preserving(max_items, None)
    }

    /// Preserve the input of an explicit derivation while enforcing the history limit.
    pub fn prune_items_over_limit_preserving(
        &self,
        max_items: u32,
        preserve_id: Option<i64>,
    ) -> SqlResult<Vec<i64>> {
        if max_items == 0 {
            return Ok(Vec::new());
        }
        let deletable_count: i64 = self.conn.query_row(
            &format!(
                    "SELECT COUNT(*) FROM clipboard_items INDEXED BY idx_prunable_items \
                     WHERE {MAINTENANCE_DELETABLE_PREDICATE}"
            ),
            [],
            |row| row.get(0),
        )?;
        if deletable_count <= max_items as i64 {
            return Ok(Vec::new());
        }
        let excess = (deletable_count - max_items as i64) as usize;
        // Read only the IDs that will actually be deleted instead of loading
        // every eligible row and truncating in memory.
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id FROM clipboard_items WHERE {MAINTENANCE_DELETABLE_PREDICATE} AND (?2 IS NULL OR id != ?2) \
             ORDER BY created_at ASC LIMIT ?1"
        ))?;
        let pruned_ids: Vec<i64> = stmt
            .query_map(params![excess as i64, preserve_id], |row| row.get(0))?
            .collect::<SqlResult<Vec<_>>>()?;
        if pruned_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.delete_items_in_chunks(&pruned_ids)?;
        Ok(pruned_ids)
    }

    /// Prune items not updated within retention_days.
    /// Returns the deleted items. retention_days == 0 means no limit.
    /// Uses updated_at so frequently re-captured content stays fresh.
    /// Favorites, tagged items, noted items, and items with a custom hotkey
    /// never expire.
    #[cfg(test)]
    pub fn prune_expired_items(&self, retention_days: u32) -> SqlResult<Vec<PrunedClipboardItem>> {
        self.prune_expired_items_with_sync_scope(retention_days, None)
            .map(|(items, _)| items)
    }

    /// Prune expired items and write any required sync tombstones in the same
    /// transaction as the item/tag deletions.
    ///
    /// Only rows matching `MAINTENANCE_DELETABLE_PREDICATE` expire; favorites,
    /// tagged items, noted items, and items with a custom hotkey are always
    /// kept.
    pub fn prune_expired_items_with_sync_scope(
        &self,
        retention_days: u32,
        sync_scope: Option<&CleanupSyncScope>,
    ) -> SqlResult<(Vec<PrunedClipboardItem>, u32)> {
        if retention_days == 0 {
            return Ok((Vec::new(), 0));
        }
        let cutoff = format!("-{} days", retention_days);
        let tx = self.conn.unchecked_transaction()?;
        let mut stmt = tx.prepare(&format!(
            "SELECT id, content_hash, content_type, is_favorite, custom_hotkey, file_data FROM clipboard_items \
             WHERE {MAINTENANCE_DELETABLE_PREDICATE} \
               AND julianday(updated_at) < julianday('now', ?1)"
        ))?;
        let expired_items: Vec<PrunedClipboardItem> = stmt
            .query_map(params![&cutoff], |row| {
                let content_type: String = row.get(2)?;
                let is_favorite: i32 = row.get(3)?;
                Ok(PrunedClipboardItem {
                    id: row.get(0)?,
                    content_hash: row.get::<_, i64>(1)? as u64,
                    content_type: ContentType::from_str(&content_type),
                    is_favorite: is_favorite != 0,
                    custom_hotkey: row.get(4).unwrap_or_default(),
                    file_data: row.get(5).unwrap_or_default(),
                })
            })?
            .collect::<SqlResult<Vec<_>>>()?;
        drop(stmt);

        let mut tombstones_written = 0;
        if let Some(scope) = sync_scope {
            let now = chrono::Utc::now().to_rfc3339();
            for item in &expired_items {
                if crate::core::sync_scope::item_in_sync_scope(
                    item.content_type,
                    item.is_favorite,
                    scope.include_images,
                    scope.favorites_only,
                ) {
                    tx.execute(
                        "INSERT INTO deleted_items (content_hash, deleted_at, device_name) \
                         VALUES (?1, ?2, ?3) \
                         ON CONFLICT(content_hash) DO UPDATE SET \
                           deleted_at = excluded.deleted_at, \
                           device_name = excluded.device_name",
                        params![item.content_hash as i64, &now, &scope.device_name],
                    )?;
                    tombstones_written += 1;
                }
            }
        }

        let expired_ids: Vec<i64> = expired_items.iter().map(|item| item.id).collect();
        for chunk in expired_ids.chunks(500) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            tx.execute(
                &format!("DELETE FROM stale_item_observations WHERE item_id IN ({placeholders})"),
                rusqlite::params_from_iter(chunk.iter()),
            )?;

            tx.execute(
                &format!("DELETE FROM clipboard_items WHERE id IN ({placeholders})"),
                rusqlite::params_from_iter(chunk.iter()),
            )?;
        }
        tx.commit()?;
        Ok((expired_items, tombstones_written))
    }

    /// Clean up tombstones older than N days.
    pub fn cleanup_old_tombstones(&self, days: i64) -> SqlResult<u32> {
        let cutoff = format!("-{days} days");
        let deleted_items = self.conn.execute(
            "DELETE FROM deleted_items WHERE deleted_at < strftime('%Y-%m-%dT%H:%M:%S', 'now', ?1)",
            params![&cutoff],
        )?;

        let unfavorited_items = self.conn.execute(
            "DELETE FROM unfavorited_items WHERE unfavorited_at < strftime('%Y-%m-%dT%H:%M:%S', 'now', ?1)",
            params![&cutoff],
        )?;
        Ok((deleted_items + unfavorited_items) as u32)
    }

    /// Remove stale sync markers that have been superseded by newer local data.
    pub fn cleanup_sync_residue(&self) -> SqlResult<u32> {
        let mut removed = 0;

        let item_tombstones: Vec<(u64, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT content_hash, deleted_at FROM deleted_items")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?))
            })?;
            rows.collect::<SqlResult<Vec<_>>>()?
        };
        for (hash, deleted_at) in item_tombstones {
            if let Some(item) = self.get_by_hash(hash)? {
                if rfc3339_newer_str(&item.updated_at.to_rfc3339(), &deleted_at) {
                    removed += self.conn.execute(
                        "DELETE FROM deleted_items WHERE content_hash = ?1",
                        params![hash as i64],
                    )?;
                }
            }
        }

        let unfavorite_markers: Vec<(u64, String)> = {
            let mut stmt = self
                .conn
                .prepare("SELECT content_hash, unfavorited_at FROM unfavorited_items")?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)? as u64, row.get::<_, String>(1)?))
            })?;
            rows.collect::<SqlResult<Vec<_>>>()?
        };
        for (hash, unfavorited_at) in unfavorite_markers {
            let newer_item_refavorite = self.get_by_hash(hash)?.is_some_and(|item| {
                item.is_favorite
                    && rfc3339_newer_str(&item.updated_at.to_rfc3339(), &unfavorited_at)
            });
            let newer_item_delete = self
                .get_item_tombstone_deleted_at(hash)?
                .is_some_and(|deleted_at| rfc3339_newer_or_equal_str(&deleted_at, &unfavorited_at));

            if newer_item_refavorite || newer_item_delete {
                removed += self.conn.execute(
                    "DELETE FROM unfavorited_items WHERE content_hash = ?1",
                    params![hash as i64],
                )?;
            }
        }

        Ok(removed as u32)
    }

    /// Record an unfavorite marker for sync propagation.
    pub fn record_unfavorite(
        &self,
        content_hash: u64,
        unfavorited_at: &str,
        device_name: &str,
    ) -> SqlResult<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO unfavorited_items (content_hash, unfavorited_at, device_name) VALUES (?1, ?2, ?3)",
            params![content_hash as i64, unfavorited_at, device_name],
        )?;
        Ok(())
    }

    /// Remove an unfavorite marker (item was re-favorited).
    pub fn remove_unfavorite(&self, content_hash: u64) -> SqlResult<()> {
        self.conn.execute(
            "DELETE FROM unfavorited_items WHERE content_hash = ?1",
            params![content_hash as i64],
        )?;
        Ok(())
    }

    /// Get unfavorited items newer than N days for sync snapshot.
    pub fn get_unfavorited_recent(&self, days: i64) -> SqlResult<Vec<(u64, String, String)>> {
        let mut stmt = self.conn.prepare(
            "SELECT content_hash, unfavorited_at, device_name FROM unfavorited_items WHERE unfavorited_at >= strftime('%Y-%m-%dT%H:%M:%S', 'now', ?1)",
        )?;
        let rows = stmt.query_map(params![format!("-{days} days")], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get(1)?, row.get(2)?))
        })?;
        rows.collect()
    }

    /// Check if an item has a local tombstone (prevents re-import after delete).
    pub fn is_item_tombstoned(&self, content_hash: u64) -> SqlResult<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM deleted_items WHERE content_hash = ?1",
            params![content_hash as i64],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Check if an item already has an unfavorite marker.
    pub fn is_item_unfavorited(&self, content_hash: u64) -> SqlResult<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM unfavorited_items WHERE content_hash = ?1",
            params![content_hash as i64],
            |row| row.get(0),
        )?;
        Ok(count > 0)
    }

    /// Get the most recent unfavorited_at timestamp of an unfavorite marker.
    pub fn get_unfavorite_deleted_at(&self, content_hash: u64) -> SqlResult<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT unfavorited_at FROM unfavorited_items WHERE content_hash = ?1 ORDER BY unfavorited_at DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![content_hash as i64])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Get the most recent deleted_at timestamp of an item tombstone.
    /// Used during merge to compare with remote item's updated_at.
    pub fn get_item_tombstone_deleted_at(&self, content_hash: u64) -> SqlResult<Option<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT deleted_at FROM deleted_items WHERE content_hash = ?1 ORDER BY deleted_at DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![content_hash as i64])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    /// Remove an item tombstone (item was recreated/updated after deletion).
    pub fn remove_item_tombstone(&self, content_hash: u64) -> SqlResult<()> {
        self.conn.execute(
            "DELETE FROM deleted_items WHERE content_hash = ?1",
            params![content_hash as i64],
        )?;
        Ok(())
    }

    /// Delete a local item by content_hash (triggered by remote tombstone).
    pub fn delete_item_by_hash(&self, content_hash: u64) -> SqlResult<bool> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM stale_item_observations WHERE item_id IN \
             (SELECT id FROM clipboard_items WHERE content_hash = ?1)",
            params![content_hash as i64],
        )?;
        let affected = tx.execute(
            "DELETE FROM clipboard_items WHERE content_hash = ?1",
            params![content_hash as i64],
        )?;
        tx.commit()?;
        Ok(affected > 0)
    }

    /// Merge data from an external database into this one.
    ///
    /// Uses `ATTACH DATABASE` to merge the source database in-process:
    /// - Items are deduplicated by `content_hash` (last-writer-wins on `updated_at`).
    /// - Tags are deduplicated by `name` (last-writer-wins on `updated_at`).
    /// - Tag associations (`item_tags`) are resolved across databases by joining
    ///   on `content_hash` (items) and `name` (tags) to handle differing
    ///   auto-increment IDs.
    /// - Tombstone tables are merged with `INSERT OR IGNORE` (duplicates skipped
    ///   via UNIQUE indexes).
    ///
    /// The source database is never modified. Both databases must have been
    /// through `init_schema()` so that their schemas match (same columns).
    pub fn merge_from(&self, source_path: &Path) -> SqlResult<MergeStats> {
        // Ensure the current WAL is flushed before attaching another DB.
        self.checkpoint()?;

        let source_str = source_path.to_string_lossy();
        self.conn
            .execute("ATTACH DATABASE ?1 AS source", params![source_str.as_ref()])?;

        // Rollback on error: best-effort DETACH.
        let result = self.merge_from_attached();
        let _ = self.conn.execute("DETACH DATABASE source", params![]);
        self.checkpoint()?;
        result
    }

    /// Inner merge logic — assumes `source` is already attached.
    fn merge_from_attached(&self) -> SqlResult<MergeStats> {
        // ── 1. Items: insert rows whose content_hash doesn't exist locally ──
        // Stale-cleanup protection fields (`existence_observed_at`,
        // `sync_pending`) are copied along: dropping them would either
        // permanently lose the capture-time existence evidence or turn a
        // not-yet-downloaded sync image into a deletable local image.
        let items_added = self.conn.execute(
            "INSERT INTO main.clipboard_items
             (content_type, full_text, content_hash, created_at, updated_at,
              image_path, rich_data, file_data, is_favorite, note,
              source_app_name, source_app_icon, image_width, image_height, size, meta_type,
              existence_observed_at, sync_pending)
             SELECT content_type, full_text, content_hash, created_at, updated_at,
                    image_path, rich_data, file_data, is_favorite, note,
                    source_app_name, source_app_icon, image_width, image_height, size,
                    COALESCE(meta_type, ''), existence_observed_at, sync_pending
             FROM source.clipboard_items s
             WHERE s.content_hash NOT IN (
                 SELECT content_hash FROM main.clipboard_items
             )",
            params![],
        )?;

        // ── 2. Items: update existing rows when source has a newer updated_at ──
        // The winning (newer) source record also wins on `sync_pending`, but
        // `existence_observed_at` follows the same non-empty-evidence rule as
        // `upsert`: an empty source value must not erase target evidence.
        let items_updated = self.conn.execute(
            "UPDATE main.clipboard_items
             SET content_type   = (SELECT s.content_type    FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 full_text      = (SELECT s.full_text       FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 updated_at     = (SELECT s.updated_at      FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 image_path     = (SELECT s.image_path      FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 rich_data      = (SELECT s.rich_data       FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 file_data      = (SELECT s.file_data       FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 is_favorite    = (SELECT s.is_favorite     FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 note           = (SELECT s.note            FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 source_app_name= (SELECT s.source_app_name FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 source_app_icon= (SELECT s.source_app_icon FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 image_width    = (SELECT s.image_width     FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 image_height   = (SELECT s.image_height    FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 size           = (SELECT s.size            FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 meta_type      = (SELECT COALESCE(s.meta_type, '') FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 existence_observed_at = (SELECT CASE WHEN s.existence_observed_at = '' THEN main.clipboard_items.existence_observed_at ELSE s.existence_observed_at END FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash),
                 sync_pending   = (SELECT s.sync_pending    FROM source.clipboard_items s WHERE s.content_hash = main.clipboard_items.content_hash)
             WHERE EXISTS (
                 SELECT 1 FROM source.clipboard_items s
                 WHERE s.content_hash = main.clipboard_items.content_hash
                   AND s.updated_at > main.clipboard_items.updated_at
             )",
            params![],
        )?;

        // ── 6. Tombstones: INSERT OR IGNORE (UNIQUE indexes prevent duplicates) ──
        self.conn.execute(
            "INSERT OR IGNORE INTO main.deleted_items (content_hash, deleted_at, device_name)
             SELECT content_hash, deleted_at, device_name FROM source.deleted_items",
            params![],
        )?;

        self.conn.execute(
            "INSERT OR IGNORE INTO main.unfavorited_items (content_hash, unfavorited_at, device_name)
             SELECT content_hash, unfavorited_at, device_name FROM source.unfavorited_items",
            params![],
        )?;

        Ok(MergeStats {
            items_added,
            items_updated,
        })
    }

    /// Find clipboard items that are candidates for stale-item cleanup.
    /// Returns transfer-free file, native-path, and locally captured image
    /// items, together with their current observation state.
    ///
    /// The shared maintenance predicate keeps every user-curated row out, so
    /// favorites, noted and custom-hotkey items are never candidates.
    ///
    /// Rows whose `updated_at` cannot be parsed are counted and skipped
    /// instead of failing the whole batch, so one corrupt row cannot disable
    /// stale cleanup for every other item (see design §5.11).
    pub fn find_stale_item_candidates(&self) -> SqlResult<(Vec<StaleItemCandidate>, u32)> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT clipboard_items.id, clipboard_items.content_hash, \
                    clipboard_items.updated_at, clipboard_items.content_type, \
                    clipboard_items.full_text, clipboard_items.image_path, \
                    clipboard_items.file_data, clipboard_items.meta_type, \
                    clipboard_items.is_favorite, clipboard_items.existence_observed_at, \
                    clipboard_items.sync_pending, \
                    obs.content_hash, obs.item_updated_at, obs.first_missing_at, \
                    obs.last_checked_at, obs.consecutive_missing_count, obs.last_status, \
                    obs.last_reason \
             FROM clipboard_items \
             LEFT JOIN stale_item_observations obs ON obs.item_id = clipboard_items.id \
             WHERE {MAINTENANCE_DELETABLE_PREDICATE} \
               AND (clipboard_items.content_type = 'file' \
                    OR clipboard_items.content_type = 'image' \
                    OR clipboard_items.meta_type = 'path') \
             ORDER BY clipboard_items.id",
        ))?;

        let mut skipped: u32 = 0;
        let candidates: Vec<StaleItemCandidate> = stmt
            .query_map([], |row| {
                let content_type_str: String = row.get(3)?;
                let is_favorite_int: i32 = row.get(8)?;
                let observation = match row.get::<_, Option<String>>(13)? {
                    Some(first_missing_raw) => {
                        // A corrupt timestamp or an out-of-range missing count
                        // must not be treated as "long ago / huge count" (that
                        // would bypass the grace period). Treat the whole
                        // observation as absent so the counter restarts.
                        let first_missing_at = first_missing_raw
                            .parse::<chrono::DateTime<chrono::Utc>>()
                            .ok();
                        let item_updated_at = row
                            .get::<_, Option<String>>(12)?
                            .unwrap_or_default()
                            .parse::<chrono::DateTime<chrono::Utc>>()
                            .ok();
                        let count_raw = row.get::<_, Option<i64>>(15)?.unwrap_or(0);
                        let count_ok = (0..=STALE_OBSERVATION_COUNT_MAX).contains(&count_raw);
                        match (first_missing_at, item_updated_at, count_ok) {
                            (Some(first_missing_at), Some(item_updated_at), true) => {
                                Some(crate::core::cache_cleanup::StaleObservation {
                                    item_id: row.get(0)?,
                                    content_hash: row.get::<_, Option<i64>>(11)?.unwrap_or(0)
                                        as u64,
                                    item_updated_at,
                                    first_missing_at,
                                    last_checked_at: row
                                        .get::<_, Option<String>>(14)?
                                        .unwrap_or_default()
                                        .parse::<chrono::DateTime<chrono::Utc>>()
                                        .unwrap_or(chrono::DateTime::UNIX_EPOCH),
                                    consecutive_missing_count: count_raw as u32,
                                    last_status: row.get(16).unwrap_or_default(),
                                    last_reason: row.get(17).unwrap_or_default(),
                                })
                            }
                            _ => None,
                        }
                    }
                    None => None,
                };
                Ok(StaleItemCandidate {
                    id: row.get(0)?,
                    content_hash: row.get::<_, i64>(1)? as u64,
                    updated_at: {
                        let s: String = row.get(2)?;
                        s.parse::<chrono::DateTime<chrono::Utc>>()
                            .map_err(|error| {
                                rusqlite::Error::FromSqlConversionFailure(
                                    2,
                                    rusqlite::types::Type::Text,
                                    Box::new(error),
                                )
                            })?
                    },
                    content_type: crate::core::types::ContentType::from_str(&content_type_str),
                    full_text: row.get(4).unwrap_or_default(),
                    image_path: row.get(5).unwrap_or_default(),
                    file_data: row.get(6).unwrap_or_default(),
                    meta_type: row.get(7).unwrap_or_default(),
                    is_favorite: is_favorite_int != 0,
                    existence_observed_at: row.get(9).unwrap_or_default(),
                    sync_pending: row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
                    observation,
                })
            })?
            .filter_map(|result| match result {
                Ok(candidate) => Some(candidate),
                Err(error) => {
                    log::warn!("find_stale_item_candidates: skipping row: {error}");
                    skipped += 1;
                    None
                }
            })
            .collect();

        Ok((candidates, skipped))
    }

    /// Delete confirmed-stale items in a transaction with identity re-check.
    ///
    /// Each candidate is re-checked within the transaction using
    /// `id + content_hash + updated_at` to ensure the record hasn't changed
    /// since the filesystem scan, and must still match the shared maintenance
    /// predicate so an item curated after the scan is kept. Sync tombstones are
    /// written for items within the sync scope.
    pub fn delete_stale_items(
        &self,
        confirmed: &[ConfirmedStaleItem],
        sync_scope: Option<&CleanupSyncScope>,
    ) -> SqlResult<DeleteItemsResult> {
        use crate::core::types::ContentType;

        type StaleDeleteRow = (String, String, String, String);

        if confirmed.is_empty() {
            return Ok(DeleteItemsResult::default());
        }

        let now = chrono::Utc::now().to_rfc3339();
        let device_name = sync_scope.map(|s| s.device_name.as_str()).unwrap_or("");
        let mut deleted: u32 = 0;
        let mut tombstones_written: u32 = 0;
        let mut hotkey_ids: Vec<i64> = Vec::new();
        let mut deleted_file_paths: Vec<String> = Vec::new();

        // Process in batches of 100.
        for chunk in confirmed.chunks(100) {
            let tx = self.conn.unchecked_transaction()?;

            for item in chunk {
                // Re-check database identity + invariant safety guards and read
                // the fields needed for deletion. Filesystem validity has
                // already been established by the stale scan; repeating that
                // classification here can make an eligible item impossible to
                // clean when an external application's temporary file changes
                // between the scan and this transaction.
                let mut stmt = tx.prepare(&format!(
                    "SELECT updated_at, content_type, file_data, custom_hotkey \
                     FROM clipboard_items \
                     WHERE id = ?1 AND content_hash = ?2 \
                       AND {MAINTENANCE_DELETABLE_PREDICATE}",
                ))?;

                let row: Option<StaleDeleteRow> = stmt
                    .query_row(params![item.id, item.content_hash as i64], |row| {
                        Ok((
                            row.get(0)?,
                            row.get(1)?,
                            row.get(2).unwrap_or_default(),
                            row.get(3).unwrap_or_default(),
                        ))
                    })
                    .optional()?;

                let Some((updated_at_str, content_type_str, file_data, custom_hotkey)) = row else {
                    continue; // Record changed — skip this item.
                };
                drop(stmt);

                let Ok(updated_at) = updated_at_str.parse::<chrono::DateTime<chrono::Utc>>() else {
                    continue;
                };
                if updated_at != item.expected_updated_at {
                    continue;
                }

                let content_type = ContentType::from_str(&content_type_str);
                if !custom_hotkey.is_empty() {
                    hotkey_ids.push(item.id);
                }

                // Write sync tombstone if applicable.
                if let Some(scope) = sync_scope {
                    if crate::core::sync_scope::item_in_sync_scope(
                        content_type,
                        false, // is_favorite is always 0 here
                        scope.include_images,
                        scope.favorites_only,
                    ) {
                        tx.execute(
                            "INSERT INTO deleted_items (content_hash, deleted_at, device_name) \
                             VALUES (?1, ?2, ?3) \
                             ON CONFLICT(content_hash) DO UPDATE SET \
                               deleted_at = excluded.deleted_at, \
                               device_name = excluded.device_name",
                            params![item.content_hash as i64, &now, device_name],
                        )?;
                        tombstones_written += 1;
                    }
                }

                if content_type == ContentType::File {
                    deleted_file_paths.extend(
                        FileData::from_json(&file_data)
                            .files
                            .into_iter()
                            .map(|file| file.path),
                    );
                }

                // Delete observation and the item itself.
                tx.execute(
                    "DELETE FROM stale_item_observations WHERE item_id = ?1",
                    params![item.id],
                )?;

                tx.execute(
                    "DELETE FROM clipboard_items WHERE id = ?1",
                    params![item.id],
                )?;
                deleted += 1;
            }

            tx.commit()?;
        }

        Ok(DeleteItemsResult {
            deleted_items: deleted,
            deleted_hotkey_item_ids: hotkey_ids,
            deleted_file_paths,
            tombstones_written,
        })
    }

    /// Clear all non-transfer clipboard history in a single transaction.
    ///
    /// Items that are favorites, tagged, or noted are retained unless their
    /// matching `include_*` flag is set. An item carrying several of those
    /// markers is deleted only when all of its matching flags are enabled.
    ///
    /// Writes deletion tombstones for all protocol-syncable content types
    /// (text, rich_text, image) to prevent history from flowing back from
    /// other devices. File items are excluded from tombstones but still
    /// deleted locally.
    pub fn clear_clipboard_history(
        &self,
        device_name: &str,
        include_favorites: bool,
        include_noted: bool,
    ) -> SqlResult<ClearClipboardResult> {
        let now = chrono::Utc::now().to_rfc3339();

        let tx = self.conn.unchecked_transaction()?;

        // Read all non-transfer items before deletion. Categorized items are
        // protected unless the user explicitly opts into deleting them.
        let mut stmt = tx.prepare(&format!(
            "SELECT id, content_hash, content_type, is_favorite, custom_hotkey, file_data \
             FROM clipboard_items \
             WHERE {CLEAR_HISTORY_SELECTION_PREDICATE}"
        ))?;

        struct ItemRow {
            id: i64,
            content_hash: i64,
            content_type: String,
            is_favorite: bool,
            custom_hotkey: String,
            file_data: String,
        }

        let rows: Vec<ItemRow> = stmt
            .query_map(params![include_favorites, include_noted], |row| {
                let is_fav: i32 = row.get(3)?;
                Ok(ItemRow {
                    id: row.get(0)?,
                    content_hash: row.get(1)?,
                    content_type: row.get(2)?,
                    is_favorite: is_fav != 0,
                    custom_hotkey: row.get(4).unwrap_or_default(),
                    file_data: row.get(5).unwrap_or_default(),
                })
            })?
            .collect::<SqlResult<Vec<_>>>()?;
        drop(stmt);

        if rows.is_empty() {
            tx.commit()?;
            return Ok(ClearClipboardResult::default());
        }

        let mut deleted_items: u32 = 0;
        let mut deleted_favorites: u32 = 0;
        let mut tombstones_written: u32 = 0;
        let mut hotkey_ids: Vec<i64> = Vec::new();
        let mut deleted_file_paths: Vec<String> = Vec::new();

        // Write tombstones for all protocol-syncable types.
        let syncable_types = ["plain_text", "rich_text", "image"];
        for row in &rows {
            if syncable_types.contains(&row.content_type.as_str()) {
                tx.execute(
                    "INSERT INTO deleted_items (content_hash, deleted_at, device_name) \
                     VALUES (?1, ?2, ?3) \
                     ON CONFLICT(content_hash) DO UPDATE SET \
                       deleted_at = excluded.deleted_at, \
                       device_name = excluded.device_name",
                    params![row.content_hash, &now, device_name],
                )?;
                tombstones_written += 1;
            }

            if row.content_type == ContentType::File.as_str() {
                deleted_file_paths.extend(
                    FileData::from_json(&row.file_data)
                        .files
                        .into_iter()
                        .map(|file| file.path),
                );
            }

            if row.is_favorite {
                deleted_favorites += 1;
            }

            if !row.custom_hotkey.is_empty() {
                hotkey_ids.push(row.id);
            }

            deleted_items += 1;
        }

        // Delete stale observations for these items.
        let item_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();

        for chunk in item_ids.chunks(100) {
            let placeholders: Vec<String> = chunk
                .iter()
                .enumerate()
                .map(|(i, _)| format!("?{}", i + 1))
                .collect();
            let sql = format!(
                "DELETE FROM stale_item_observations WHERE item_id IN ({})",
                placeholders.join(",")
            );
            let params_refs: Vec<&dyn rusqlite::types::ToSql> = chunk
                .iter()
                .map(|id| id as &dyn rusqlite::types::ToSql)
                .collect();
            tx.execute(&sql, params_refs.as_slice())?;
        }

        // Delete all clipboard_items.
        for chunk in item_ids.chunks(100) {
            let placeholders: Vec<String> = chunk
                .iter()
                .enumerate()
                .map(|(i, _)| format!("?{}", i + 1))
                .collect();
            let sql = format!(
                "DELETE FROM clipboard_items WHERE id IN ({})",
                placeholders.join(",")
            );
            let params_refs: Vec<&dyn rusqlite::types::ToSql> = chunk
                .iter()
                .map(|id| id as &dyn rusqlite::types::ToSql)
                .collect();
            tx.execute(&sql, params_refs.as_slice())?;
        }

        tx.commit()?;

        Ok(ClearClipboardResult {
            deleted_items,
            deleted_favorites,
            deleted_hotkey_item_ids: hotkey_ids,
            deleted_file_paths,
            tombstones_written,
        })
    }
}

fn rfc3339_newer_str(a: &str, b: &str) -> bool {
    match (
        a.parse::<chrono::DateTime<chrono::Utc>>(),
        b.parse::<chrono::DateTime<chrono::Utc>>(),
    ) {
        (Ok(a), Ok(b)) => a > b,
        _ => a > b,
    }
}

fn rfc3339_newer_or_equal_str(a: &str, b: &str) -> bool {
    match (
        a.parse::<chrono::DateTime<chrono::Utc>>(),
        b.parse::<chrono::DateTime<chrono::Utc>>(),
    ) {
        (Ok(a), Ok(b)) => a >= b,
        _ => a >= b,
    }
}

fn row_to_item(row: &rusqlite::Row<'_>) -> SqlResult<ClipboardItem> {
    let ct_str: String = row.get(1)?;
    // Lazy reclassification: if migration v4 hasn't been applied yet (legacy DB),
    // normalize link/path/color content_type to plain_text with the corresponding
    // meta_type. Only sets meta_type when it's empty to avoid overwriting.
    let (ct_str, lazy_meta) = match ct_str.as_str() {
        "link" => ("plain_text".to_string(), Some("link")),
        "path" => ("plain_text".to_string(), Some("path")),
        "color" => ("plain_text".to_string(), Some("color")),
        _ => (ct_str, None),
    };
    let created_str: String = row.get(4)?;
    let updated_str: String = row.get(5)?;
    let image_path: String = row.get(6).unwrap_or_default();
    let rich_data: String = row.get(7).unwrap_or_default();
    let file_data: String = row.get(8).unwrap_or_default();
    let is_favorite: i32 = row.get(9).unwrap_or(0);
    let note: String = row.get(10).unwrap_or_default();
    let source_app_name: String = row.get(11).unwrap_or_default();
    let source_app_icon: String = row.get(12).unwrap_or_default();
    let image_width: i32 = row.get(13).unwrap_or(0);
    let image_height: i32 = row.get(14).unwrap_or(0);
    let size: i64 = row.get(15).unwrap_or(0);
    let meta_type: String = row.get(16).unwrap_or_default();
    let meta_type = if meta_type.is_empty() {
        lazy_meta.map(|s| s.to_string()).unwrap_or(meta_type)
    } else {
        meta_type
    };
    Ok(ClipboardItem {
        id: row.get(0)?,
        content_type: ContentType::from_str(&ct_str),
        full_text: row.get(2)?,
        content_hash: row.get::<_, i64>(3)? as u64,
        created_at: created_str.parse().unwrap_or_else(|_| {
            log::warn!("[db] unparseable created_at timestamp: {created_str:?}");
            chrono::DateTime::UNIX_EPOCH
        }),
        updated_at: updated_str.parse().unwrap_or_else(|_| {
            log::warn!("[db] unparseable updated_at timestamp: {updated_str:?}");
            chrono::DateTime::UNIX_EPOCH
        }),
        image_path,
        image_width: image_width as u32,
        image_height: image_height as u32,
        rich_data,
        file_data,
        is_favorite: is_favorite != 0,
        note,
        source_app_name,
        source_app_icon,
        size,
        transfer_badges: Vec::new(), // filled later via batch query
        meta_type,
        custom_hotkey: row.get(17).unwrap_or_default(),
        custom_hotkey_format: row.get(18).unwrap_or_default(),
        existence_observed_at: row.get(19).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analysis_connection_does_not_create_files_or_repeat_startup_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("worker.db");
        assert!(Database::open_worker(path.to_str().unwrap()).is_err());
        assert!(!path.exists());
        let db = Database::open(path.to_str().unwrap()).unwrap();
        let item = ClipboardItem::new_text(0, "worker test", ContentType::PlainText, None, None);
        db.upsert(&item).unwrap();
        let large_icon = "x".repeat(SOURCE_APP_ICON_INLINE_LIMIT + 1);
        db.conn.execute("UPDATE clipboard_items SET source_app_icon = ?1", [&large_icon]).unwrap();
        let worker = Database::open_worker(path.to_str().unwrap()).unwrap();
        assert_eq!(worker.conn.total_changes(), 0);
        assert_eq!(worker.conn.query_row("SELECT length(source_app_icon) FROM clipboard_items", [], |row| row.get::<_, usize>(0)).unwrap(), large_icon.len());
        assert_eq!(worker.get_by_hash(item.content_hash).unwrap().unwrap().full_text, "worker test");
    }

    #[test]
    fn item_limit_count_uses_a_small_covering_index_instead_of_history_rows() {
        let db = Database::open(":memory:").unwrap();
        let plan: Vec<String> = db.conn.prepare(
            "EXPLAIN QUERY PLAN SELECT COUNT(*) FROM clipboard_items INDEXED BY idx_prunable_items
             WHERE meta_type != 'transfer' AND is_favorite = 0
               AND custom_hotkey = '' AND note = ''",
        ).unwrap().query_map([], |row| row.get(3)).unwrap()
            .collect::<SqlResult<_>>().unwrap();
        assert!(plan.iter().any(|line| line.contains("idx_prunable_items") && line.contains("COVERING")), "{plan:?}");
    }

    #[test]
    fn source_choices_reuse_cached_metadata_until_database_changes() {
        let db = Database::open(":memory:").unwrap();
        insert_item(&db, 1, "one", "2026-01-01T00:00:00Z");
        insert_item(&db, 2, "two", "2026-01-01T00:00:00Z");
        db.conn
            .execute("UPDATE clipboard_items SET source_app_name = 'Editor'", [])
            .unwrap();
        let first = db.source_apps().unwrap();
        assert_eq!(first.names, ["Editor"]);
        db.load_filtered(&ClipboardFilters::default(), 200, "updated_at")
            .unwrap();
        assert!(Arc::ptr_eq(&first, &db.source_apps().unwrap()));
        db.conn
            .execute(
                "UPDATE clipboard_items SET source_app_name = 'Browser' WHERE content_hash = 1",
                [],
            )
            .unwrap();
        let changed = db.source_apps().unwrap();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(changed.names, ["Browser", "Editor"]);
        db.conn
            .execute("DELETE FROM clipboard_items WHERE content_hash = 1", [])
            .unwrap();
        assert_eq!(db.source_app_names().unwrap(), ["Editor"]);
    }

    #[test]
    fn source_choices_refresh_after_another_connection_commits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sources.db");
        let db = Database::open(path.to_str().unwrap()).unwrap();
        insert_item(&db, 1, "one", "2026-01-01T00:00:00Z");
        db.conn
            .execute("UPDATE clipboard_items SET source_app_name = 'Editor'", [])
            .unwrap();
        let first = db.source_apps().unwrap();
        let other = Connection::open(&path).unwrap();
        other
            .execute("UPDATE clipboard_items SET source_app_name = 'Browser'", [])
            .unwrap();
        let changed = db.source_apps().unwrap();
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(changed.names, ["Browser"]);
    }

    static TEMP_DB_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    fn temp_db(name: &str) -> (std::path::PathBuf, Database) {
        let counter = TEMP_DB_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "clippi-merge-test-{}-{}-{}-{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            counter
        ));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("clippi.db");
        // Remove stale file if present.
        let _ = std::fs::remove_file(&path);
        let db = Database::open(&path.to_string_lossy()).unwrap();
        (path, db)
    }

    fn insert_item(db: &Database, hash: u64, text: &str, updated: &str) {
        db.conn.execute(
            "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type)
             VALUES ('plain_text', ?1, ?2, ?3, ?4, '')",
            rusqlite::params![text, hash as i64, updated, updated],
        )
        .unwrap();
    }

    #[test]
    fn migration_checkpoint_rejects_busy_wal() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.db");
        let db = Database::open(path.to_str().unwrap()).unwrap();
        db.conn
            .busy_timeout(std::time::Duration::from_millis(50))
            .unwrap();
        insert_item(&db, 1, "first", "2026-01-01T00:00:00Z");
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let _: i64 = reader
            .query_row("SELECT count(*) FROM clipboard_items", [], |row| row.get(0))
            .unwrap();
        insert_item(&db, 2, "second", "2026-01-02T00:00:00Z");
        assert!(db.checkpoint_for_migration().is_err());
        reader.execute_batch("COMMIT").unwrap();
        db.checkpoint_for_migration().unwrap();
    }

    fn count_items(db: &Database) -> usize {
        db.conn
            .query_row("SELECT COUNT(*) FROM clipboard_items", [], |r| {
                r.get::<_, usize>(0)
            })
            .unwrap()
    }

    fn item_id(db: &Database, hash: u64) -> i64 {
        db.conn
            .query_row(
                "SELECT id FROM clipboard_items WHERE content_hash = ?1",
                rusqlite::params![hash as i64],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn remaining_texts(db: &Database) -> Vec<String> {
        db.conn
            .prepare("SELECT full_text FROM clipboard_items ORDER BY created_at ASC")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .filter_map(Result::ok)
            .collect()
    }

    // ── merge_from tests ──

    #[test]
    fn merge_adds_new_items() {
        let (src_path, src) = temp_db("src");
        let (_tgt_path, tgt) = temp_db("tgt");

        insert_item(&src, 100, "hello", "2025-01-01T00:00:00Z");
        // Target has different item
        insert_item(&tgt, 200, "world", "2025-01-01T00:00:00Z");

        let stats = tgt.merge_from(&src_path).unwrap();
        assert_eq!(stats.items_added, 1);
        assert_eq!(stats.items_updated, 0);
        assert_eq!(count_items(&tgt), 2); // both items present
    }

    #[test]
    fn merge_skips_duplicate_by_hash() {
        let (src_path, src) = temp_db("src");
        let (_tgt_path, tgt) = temp_db("tgt");

        insert_item(&src, 100, "hello", "2025-01-01T00:00:00Z");
        insert_item(&tgt, 100, "hello-old", "2024-06-01T00:00:00Z");

        let stats = tgt.merge_from(&src_path).unwrap();
        assert_eq!(stats.items_added, 0);
        // Source is newer → should update
        assert_eq!(stats.items_updated, 1);
        assert_eq!(count_items(&tgt), 1);
    }

    #[test]
    fn merge_preserves_newer_target_item() {
        let (src_path, src) = temp_db("src");
        let (_tgt_path, tgt) = temp_db("tgt");

        // Source has older version
        insert_item(&src, 100, "hello-old", "2024-06-01T00:00:00Z");
        // Target has newer version
        insert_item(&tgt, 100, "hello-new", "2025-01-01T00:00:00Z");

        let stats = tgt.merge_from(&src_path).unwrap();
        assert_eq!(stats.items_added, 0);
        assert_eq!(stats.items_updated, 0); // source is older, no update
        assert_eq!(count_items(&tgt), 1);

        // Verify target text wasn't changed.
        let text: String = tgt
            .conn
            .query_row(
                "SELECT full_text FROM clipboard_items WHERE content_hash = 100",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(text, "hello-new");
    }

    #[test]
    fn merge_preserves_cleanup_protection_fields() {
        // Stale-cleanup protection fields must survive a database merge:
        // 100 is a new row (INSERT path), 101 is updated by a newer source
        // row, 102 is updated by a source row without existence evidence.
        let (src_path, src) = temp_db("src-protect");
        let (_tgt_path, tgt) = temp_db("tgt-protect");

        // 100: only in source — carry over evidence + pending flag.
        src.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, source_app_icon, existence_observed_at, sync_pending) \
                 VALUES ('image', '', 100, '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z', \
                         '/tmp/src/100.png', 'Sync', 'icon', '2025-01-01T00:00:00Z', 1)",
                [],
            )
            .unwrap();

        // 101: target is older and locally captured (pending=0); the newer
        // source row points at a not-yet-downloaded sync blob (pending=1).
        // The winning source record must win on sync_pending, otherwise the
        // merged row pairs a missing blob path with an unprotected state.
        tgt.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, source_app_icon, existence_observed_at, sync_pending) \
                 VALUES ('image', '', 101, '2024-01-01T00:00:00Z', '2024-01-01T00:00:00Z', \
                         '/tmp/tgt/101.png', 'Local App', 'icon', '2024-01-01T00:00:00Z', 0)",
                [],
            )
            .unwrap();
        src.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, source_app_icon, existence_observed_at, sync_pending) \
                 VALUES ('image', '', 101, '2024-01-01T00:00:00Z', '2025-01-01T00:00:00Z', \
                         '/tmp/src/101.png', '', '', '2025-01-01T00:00:00Z', 1)",
                [],
            )
            .unwrap();

        // 102: target has capture evidence, the newer source row has none —
        // the non-empty evidence rule must keep the target value.
        tgt.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, source_app_icon, existence_observed_at, sync_pending) \
                 VALUES ('image', '', 102, '2024-01-01T00:00:00Z', '2024-01-01T00:00:00Z', \
                         '/tmp/tgt/102.png', 'Local App', 'icon', '2024-01-01T00:00:00Z', 0)",
                [],
            )
            .unwrap();
        src.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, source_app_icon, existence_observed_at, sync_pending) \
                 VALUES ('image', '', 102, '2024-01-01T00:00:00Z', '2025-01-01T00:00:00Z', \
                         '/tmp/src/102.png', '', '', '', 0)",
                [],
            )
            .unwrap();

        let stats = tgt.merge_from(&src_path).unwrap();
        assert_eq!(stats.items_added, 1);
        assert_eq!(stats.items_updated, 2);

        let row = |hash: i64| -> (String, i64) {
            tgt.conn
                .query_row(
                    "SELECT existence_observed_at, sync_pending FROM clipboard_items \
                     WHERE content_hash = ?1",
                    [hash],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap()
        };

        // 100: new row keeps both protection fields.
        assert_eq!(row(100), ("2025-01-01T00:00:00Z".to_string(), 1));
        // 101: newer source record wins on sync_pending and evidence.
        assert_eq!(row(101), ("2025-01-01T00:00:00Z".to_string(), 1));
        // 102: empty source evidence must not erase target evidence.
        assert_eq!(row(102), ("2024-01-01T00:00:00Z".to_string(), 0));
    }

    #[test]
    fn merge_tombstones_are_inserted() {
        let (src_path, src) = temp_db("src");
        let (_tgt_path, tgt) = temp_db("tgt");

        // Insert a deleted item tombstone in source.
        src.conn
            .execute(
                "INSERT INTO deleted_items (content_hash, deleted_at, device_name) VALUES (999, '2025-01-01T00:00:00Z', 'test')",
                [],
            )
            .unwrap();

        let stats = tgt.merge_from(&src_path).unwrap();

        let tombstones: usize = tgt
            .conn
            .query_row("SELECT COUNT(*) FROM deleted_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombstones, 1);
        // Stats don't track tombstones separately.
        assert_eq!(stats.items_added + stats.items_updated, 0);
    }

    #[test]
    fn merge_both_directions_same_result() {
        // Merging A→B should produce the same item count as B→A (union).
        let (a_path, a) = temp_db("a");
        let (_b_path, b) = temp_db("b");
        let (c_path, c) = temp_db("c"); // copy of B for reverse merge

        insert_item(&a, 100, "hello", "2025-01-01T00:00:00Z");
        insert_item(&b, 200, "world", "2025-01-01T00:00:00Z");
        insert_item(&c, 200, "world", "2025-01-01T00:00:00Z");

        // A → B
        b.merge_from(&a_path).unwrap();
        // B (now merged) ← A (reverse)
        a.merge_from(&c_path).unwrap();

        assert_eq!(count_items(&a), 2);
        assert_eq!(count_items(&b), 2);
    }

    // ── prune_items_over_limit ──────────────────────────────────────────

    #[test]
    fn prune_excess_max_items_zero_does_nothing() {
        let (_path, db) = temp_db("prune-max-zero");
        insert_item(&db, 1, "a", "2025-01-01T00:00:00Z");
        insert_item(&db, 2, "b", "2025-01-01T00:00:00Z");
        assert_eq!(count_items(&db), 2);
        let removed = db.prune_items_over_limit(0).unwrap();
        assert!(removed.is_empty());
        assert_eq!(count_items(&db), 2);
    }

    #[test]
    fn transfer_backing_rows_do_not_consume_history_limits_or_expire() {
        let (_path, db) = temp_db("prune-transfer-backing");
        insert_item(&db, 1, "ordinary", "2025-01-01T00:00:00Z");
        db.conn
            .execute(
                "INSERT INTO clipboard_items
                 (content_type, full_text, content_hash, created_at, updated_at, meta_type)
                 VALUES ('file', 'transfer.bin', 2, '2020-01-01T00:00:00Z',
                         '2020-01-01T00:00:00Z', 'transfer')",
                [],
            )
            .unwrap();

        assert!(db.prune_items_over_limit(1).unwrap().is_empty());
        assert_eq!(db.prune_expired_items(1).unwrap().len(), 1);
        assert_eq!(count_items(&db), 1);
        let remaining_meta: String = db
            .conn
            .query_row("SELECT meta_type FROM clipboard_items", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(remaining_meta, "transfer");
    }

    #[test]
    fn prune_excess_removes_oldest_non_favorites() {
        let (_path, db) = temp_db("prune-max-excess");
        insert_item(&db, 1, "oldest", "2025-01-01T00:00:00Z");
        insert_item(&db, 2, "middle", "2025-01-02T00:00:00Z");
        insert_item(&db, 3, "newest", "2025-01-03T00:00:00Z");
        assert_eq!(count_items(&db), 3);

        let removed = db.prune_items_over_limit(2).unwrap();
        assert_eq!(removed.len(), 1);
        // Oldest should be removed.
        let remaining: Vec<String> = db
            .conn
            .prepare("SELECT full_text FROM clipboard_items ORDER BY created_at ASC")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        assert_eq!(remaining, vec!["middle".to_string(), "newest".to_string()]);
    }

    #[test]
    fn prune_excess_keeps_favorites() {
        let (_path, db) = temp_db("prune-max-fav");
        // Insert 3 non-fav items.
        insert_item(&db, 1, "a", "2025-01-01T00:00:00Z");
        insert_item(&db, 2, "b", "2025-01-01T00:00:00Z");
        insert_item(&db, 3, "c", "2025-01-01T00:00:00Z");
        // Make item 'a' a favorite.
        db.conn
            .execute(
                "UPDATE clipboard_items SET is_favorite = 1 WHERE full_text = 'a'",
                [],
            )
            .unwrap();
        assert_eq!(count_items(&db), 3);

        // Only 2 non-fav items, limit = 1 → should remove oldest non-fav.
        let removed = db.prune_items_over_limit(1).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(count_items(&db), 2);

        // Remaining: the favorite + 1 non-fav.
        let remaining: Vec<String> = db
            .conn
            .prepare("SELECT full_text FROM clipboard_items ORDER BY created_at ASC")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .filter_map(|r| r.ok())
            .collect();
        // 'a' is fav, 'b' was oldest non-fav, so 'c' remains as non-fav.
        assert!(remaining.contains(&"a".to_string()));
        assert!(remaining.contains(&"c".to_string()));
    }

    #[test]
    fn prune_excess_does_not_over_prune() {
        let (_path, db) = temp_db("prune-max-exact");
        insert_item(&db, 1, "a", "2025-01-01T00:00:00Z");
        insert_item(&db, 2, "b", "2025-01-01T00:00:00Z");
        assert_eq!(count_items(&db), 2);
        let removed = db.prune_items_over_limit(2).unwrap();
        assert!(removed.is_empty());
        assert_eq!(count_items(&db), 2);
    }

    // ── prune_expired_items ─────────────────────────────────────────────

    #[test]
    fn prune_expired_retention_zero_does_nothing() {
        let (_path, db) = temp_db("prune-exp-zero");
        insert_item(&db, 1, "old", "2020-01-01T00:00:00Z");
        assert_eq!(count_items(&db), 1);
        let removed = db.prune_expired_items(0).unwrap();
        assert!(removed.is_empty());
        assert_eq!(count_items(&db), 1);
    }

    #[test]
    fn prune_expired_removes_old_items() {
        let (_path, db) = temp_db("prune-exp-old");
        // Insert an item with very old updated_at.
        db.conn
            .execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type)
                 VALUES ('plain_text', 'old_item', 1, '2020-01-01T00:00:00Z', '2020-01-01T00:00:00Z', '')",
                [],
            )
            .unwrap();
        // Insert a recent item.
        db.conn
            .execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type)
                 VALUES ('plain_text', 'recent_item', 2, datetime('now'), datetime('now'), '')",
                [],
            )
            .unwrap();
        assert_eq!(count_items(&db), 2);

        // With 30-day retention, only the old item should be removed.
        let removed = db.prune_expired_items(30).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].content_hash, 1);
        assert_eq!(removed[0].content_type, ContentType::PlainText);
        assert_eq!(count_items(&db), 1);

        let remaining: String = db
            .conn
            .query_row("SELECT full_text FROM clipboard_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, "recent_item");
    }

    #[test]
    fn prune_expired_writes_sync_tombstones_atomically() {
        let (_path, db) = temp_db("prune-exp-sync");
        insert_item(&db, 77, "old", "2020-01-01T00:00:00Z");
        let scope = CleanupSyncScope {
            include_images: true,
            favorites_only: false,
            device_name: "test-device".to_string(),
        };

        let (removed, tombstones) = db
            .prune_expired_items_with_sync_scope(30, Some(&scope))
            .unwrap();

        assert_eq!(removed.len(), 1);
        assert_eq!(tombstones, 1);
        assert_eq!(count_items(&db), 0);
        assert!(db.is_item_tombstoned(77).unwrap());
    }

    #[test]
    fn prune_expired_rolls_back_when_tombstone_write_fails() {
        let (_path, db) = temp_db("prune-exp-sync-rollback");
        insert_item(&db, 78, "old", "2020-01-01T00:00:00Z");
        db.conn
            .execute_batch(
                "CREATE TRIGGER reject_expiry_tombstone \
                 BEFORE INSERT ON deleted_items \
                 BEGIN SELECT RAISE(ABORT, 'reject tombstone'); END;",
            )
            .unwrap();
        let scope = CleanupSyncScope {
            include_images: true,
            favorites_only: false,
            device_name: "test-device".to_string(),
        };

        assert!(db
            .prune_expired_items_with_sync_scope(30, Some(&scope))
            .is_err());
        assert_eq!(count_items(&db), 1);
        assert!(!db.is_item_tombstoned(78).unwrap());
    }

    #[test]
    fn prune_expired_compares_rfc3339_timestamps_by_time_value() {
        let (_path, db) = temp_db("prune-exp-rfc3339");
        db.conn
            .execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type)
                 VALUES (
                     'plain_text',
                     'older_than_one_day',
                     1,
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-25 hours'),
                     strftime('%Y-%m-%dT%H:%M:%SZ', 'now', '-25 hours'),
                     ''
                 )",
                [],
            )
            .unwrap();

        let removed = db.prune_expired_items(1).unwrap();

        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].content_hash, 1);
        assert_eq!(count_items(&db), 0);
    }

    #[test]
    fn prune_expired_keeps_favorites() {
        let (_path, db) = temp_db("prune-exp-fav");
        db.conn
            .execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type, is_favorite)
                 VALUES ('plain_text', 'fav_old', 1, '2020-01-01T00:00:00Z', '2020-01-01T00:00:00Z', '', 1)",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type)
                 VALUES ('plain_text', 'nonfav_old', 2, '2020-01-01T00:00:00Z', '2020-01-01T00:00:00Z', '')",
                [],
            )
            .unwrap();
        assert_eq!(count_items(&db), 2);

        let removed = db.prune_expired_items(30).unwrap();
        assert_eq!(removed.len(), 1);
        assert_eq!(count_items(&db), 1);

        let remaining: String = db
            .conn
            .query_row("SELECT full_text FROM clipboard_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(remaining, "fav_old");
    }

    #[test]
    fn prune_expired_keeps_hotkey_items() {
        let (_path, db) = temp_db("prune-exp-hotkey");
        insert_item(&db, 1, "hotkey_old", "2020-01-01T00:00:00Z");
        db.set_item_hotkey(item_id(&db, 1), "Ctrl+Alt+1", "")
            .unwrap();

        let removed = db.prune_expired_items(30).unwrap();

        assert!(removed.is_empty());
        assert_eq!(remaining_texts(&db), vec!["hotkey_old".to_string()]);
    }

    #[test]
    fn prune_expired_keeps_noted_items() {
        let (_path, db) = temp_db("prune-exp-noted");
        insert_item(&db, 1, "noted_old", "2020-01-01T00:00:00Z");
        db.update_note(item_id(&db, 1), "remember this").unwrap();
        // update_note refreshes updated_at; reset it so only the note itself
        // can keep the row alive.
        db.conn
            .execute(
                "UPDATE clipboard_items SET updated_at = '2020-01-01T00:00:00Z'",
                [],
            )
            .unwrap();
        insert_item(&db, 2, "plain_old", "2020-01-01T00:00:00Z");

        let removed = db.prune_expired_items(30).unwrap();

        assert_eq!(removed.len(), 1);
        assert_eq!(removed[0].content_hash, 2);
        assert_eq!(remaining_texts(&db), vec!["noted_old".to_string()]);
    }

    #[test]
    fn prune_expired_recent_items_not_removed() {
        let (_path, db) = temp_db("prune-exp-recent");
        db.conn
            .execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type)
                 VALUES ('plain_text', 'today', 1, datetime('now'), datetime('now'), '')",
                [],
            )
            .unwrap();
        assert_eq!(count_items(&db), 1);

        // With 7-day retention, a brand-new item should stay.
        let removed = db.prune_expired_items(7).unwrap();
        assert!(removed.is_empty());
        assert_eq!(count_items(&db), 1);
    }

    #[test]
    fn get_all_custom_item_hotkeys_reads_beyond_loaded_item_pages() {
        let (_path, db) = temp_db("all-hotkeys");
        insert_item(&db, 1, "plain", "2025-01-01T00:00:00Z");
        insert_item(&db, 2, "hotkey", "2025-01-02T00:00:00Z");
        let hotkey_id: i64 = db
            .conn
            .query_row(
                "SELECT id FROM clipboard_items WHERE content_hash = 2",
                [],
                |row| row.get(0),
            )
            .unwrap();
        db.set_item_hotkey(hotkey_id, "Ctrl+Alt+2", "").unwrap();

        let hotkeys = db.get_all_custom_item_hotkeys().unwrap();

        assert_eq!(hotkeys, vec![(hotkey_id, "Ctrl+Alt+2".to_string())]);
    }

    #[test]
    fn titlebar_stats_are_zero_for_an_empty_database() {
        let (_path, db) = temp_db("empty-titlebar-stats");

        let stats = db.load_titlebar_stats().unwrap();

        assert!(!stats.has_hotkey_items);
        assert!(!stats.has_favorite_items);
        assert_eq!(stats.clearable_history_count, 0);
    }

    #[test]
    fn titlebar_stats_reuse_the_revision_cache_until_a_write_lands() {
        let (path, db) = temp_db("titlebar-stats-cache");
        TITLEBAR_STATS_QUERIES.with(|count| count.set(0));
        let query_count = || TITLEBAR_STATS_QUERIES.with(|count| count.get());

        let empty = db.load_titlebar_stats().unwrap();
        assert_eq!(empty.clearable_history_count, 0);
        assert_eq!(query_count(), 1, "first read must query");

        // A read (here: the list load that precedes every keystroke) does not
        // move the revision, so the aggregate stays cached.
        db.load_filtered(&ClipboardFilters::default(), 200, "updated_at")
            .unwrap();
        assert_eq!(db.load_titlebar_stats().unwrap().clearable_history_count, 0);
        assert_eq!(query_count(), 1, "a read must be served from the cache");

        // A write on this connection bumps `total_changes` and must invalidate.
        insert_item(&db, 1, "one", "2026-01-01T00:00:00Z");
        assert_eq!(db.load_titlebar_stats().unwrap().clearable_history_count, 1);
        assert_eq!(query_count(), 2, "a write must invalidate the cache");

        // Favorite and hotkey flags are part of the same aggregate.
        db.set_favorite(item_id(&db, 1), true).unwrap();
        let favorited = db.load_titlebar_stats().unwrap();
        assert!(favorited.has_favorite_items);
        assert_eq!(favorited.clearable_history_count, 1);
        assert_eq!(query_count(), 3);

        db.set_item_hotkey(item_id(&db, 1), "Ctrl+Alt+1", "text")
            .unwrap();
        assert!(db.load_titlebar_stats().unwrap().has_hotkey_items);
        assert_eq!(query_count(), 4);

        // A commit from another connection (sync, cleanup, import) moves
        // `PRAGMA data_version` and must invalidate as well.
        let other = Connection::open(&path).unwrap();
        other
            .execute(
                "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, meta_type)
                 VALUES ('plain_text', 'two', 2, '2026-01-02T00:00:00Z', '2026-01-02T00:00:00Z', '')",
                [],
            )
            .unwrap();
        assert_eq!(db.load_titlebar_stats().unwrap().clearable_history_count, 2);
        assert_eq!(
            query_count(),
            5,
            "a commit from another connection must invalidate the cache"
        );
    }

    #[test]
    fn stale_delete_rechecks_identity_and_returns_deleted_file_paths() {
        let (path, db) = temp_db("stale-identity");
        let missing_file = path.parent().unwrap().join("missing.txt");
        let file_data = FileData {
            files: vec![crate::core::types::FileInfo {
                name: "missing.txt".into(),
                path: missing_file.to_string_lossy().into_owned(),
                is_dir: false,
            }],
            transfer: false,
            remote_hash: String::new(),
        }
        .to_json();
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, file_data, \
                  meta_type, existence_observed_at) \
                 VALUES ('file', 'missing.txt', 201, ?1, ?1, ?2, '', ?3)",
                params!["2026-07-28T00:00:00Z", file_data, "2026-07-28T00:00:00Z"],
            )
            .unwrap();

        let t0 = "2026-07-28T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();

        // The record changes after classification but before deletion: the
        // in-transaction identity re-check must skip it.
        let confirmed = vec![crate::core::cache_cleanup::ConfirmedStaleItem {
            id: db.get_by_hash(201).unwrap().unwrap().id,
            content_hash: 201,
            expected_updated_at: t0,
        }];
        db.conn
            .execute(
                "UPDATE clipboard_items SET updated_at = ?1 WHERE content_hash = 201",
                params!["2026-07-28T00:00:01Z"],
            )
            .unwrap();
        let skipped = db.delete_stale_items(&confirmed, None).unwrap();
        assert_eq!(skipped.deleted_items, 0);
        assert_eq!(count_items(&db), 1);

        // The next unified classification sees the current row as stale and
        // deletes it immediately, reporting paths for transfer refresh.
        let mut stats = crate::core::cache_cleanup::CleanupStats::default();
        crate::core::cache_cleanup::run_stale_scan(
            &db,
            t0 + chrono::Duration::seconds(1),
            None,
            &mut stats,
        );
        assert_eq!(stats.stale_eligible, 1);
        assert_eq!(stats.stale_items, 1);
        assert_eq!(
            stats.deleted_file_paths,
            vec![missing_file.to_string_lossy().into_owned()]
        );
        assert_eq!(count_items(&db), 0);
    }

    #[test]
    fn stale_delete_trusts_scan_result_without_reclassifying_filesystem() {
        let (path, db) = temp_db("stale-no-reclassify");
        let temporary_file = path.parent().unwrap().join("screenshot-temp.png");
        let file_data = FileData {
            files: vec![crate::core::types::FileInfo {
                name: "screenshot-temp.png".into(),
                path: temporary_file.to_string_lossy().into_owned(),
                is_dir: false,
            }],
            transfer: false,
            remote_hash: String::new(),
        }
        .to_json();
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, file_data, \
                  meta_type, existence_observed_at) \
                 VALUES ('file', 'screenshot-temp.png', 202, ?1, ?1, ?2, '', ?3)",
                params!["2026-07-28T00:00:00Z", file_data, "2026-07-28T00:00:00Z"],
            )
            .unwrap();

        let updated_at = "2026-07-28T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let confirmed = vec![crate::core::cache_cleanup::ConfirmedStaleItem {
            id: db.get_by_hash(202).unwrap().unwrap().id,
            content_hash: 202,
            expected_updated_at: updated_at,
        }];

        // The scan owns validity classification. Even if filesystem state
        // changes before the transaction, deletion only checks that the same
        // database row still matches the maintenance predicate.
        std::fs::write(&temporary_file, b"temporary screenshot").unwrap();
        let result = db.delete_stale_items(&confirmed, None).unwrap();

        assert_eq!(result.deleted_items, 1);
        assert!(db.get_by_hash(202).unwrap().is_none());
        std::fs::remove_file(temporary_file).unwrap();
    }

    #[test]
    fn clear_clipboard_history_preserves_favorites_by_default() {
        let (_path, db) = temp_db("clear-preserve-favorites");
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, is_favorite) \
                 VALUES ('plain_text', 'normal', 401, ?1, ?1, 0), \
                        ('plain_text', 'favorite', 402, ?1, ?1, 1)",
                params!["2026-07-28T00:00:00Z"],
            )
            .unwrap();

        let result = db
            .clear_clipboard_history("test-device", false, false)
            .unwrap();

        assert_eq!(result.deleted_items, 1);
        assert_eq!(result.deleted_favorites, 0);
        assert!(db.get_by_hash(401).unwrap().is_none());
        assert!(db.get_by_hash(402).unwrap().is_some());
    }

    #[test]
    fn clear_clipboard_history_preserves_noted_items_by_default() {
        let (_path, db) = temp_db("clear-preserve-noted");
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, note) \
                 VALUES ('plain_text', 'plain', 801, ?1, ?1, ''), \
                        ('plain_text', 'noted', 802, ?1, ?1, 'remember this')",
                params!["2026-07-28T00:00:00Z"],
            )
            .unwrap();

        let result = db
            .clear_clipboard_history("test-device", false, false)
            .unwrap();

        assert_eq!(result.deleted_items, 1);
        assert!(db.get_by_hash(801).unwrap().is_none());
        assert!(db.get_by_hash(802).unwrap().is_some());
    }

    #[test]
    fn clear_clipboard_history_include_noted_does_not_override_other_protections() {
        let (_path, db) = temp_db("clear-include-noted");
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, note, is_favorite) \
                 VALUES ('plain_text', 'plain', 901, ?1, ?1, '', 0), \
                        ('plain_text', 'noted-favorite', 902, ?1, ?1, 'keep', 1), \
                        ('plain_text', 'noted', 903, ?1, ?1, 'remember this', 0)",
                params!["2026-07-28T00:00:00Z"],
            )
            .unwrap();

        // Noted items are included, but the favorite among them stays because
        // favorites were not included.
        let result = db
            .clear_clipboard_history("test-device", false, true)
            .unwrap();

        assert_eq!(result.deleted_items, 2);
        assert_eq!(result.deleted_favorites, 0);
        assert!(db.get_by_hash(901).unwrap().is_none());
        assert!(db.get_by_hash(902).unwrap().is_some());
        assert!(db.get_by_hash(903).unwrap().is_none());
    }

    #[test]
    fn obsolete_observation_timestamps_do_not_gate_stale_cleanup() {
        let (_path, db) = temp_db("stale-corrupt-obs");
        let images_dir = crate::core::paths::images_dir();
        let missing = images_dir.join(format!(
            "missing-local-{}-{}.png",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name) \
                 VALUES ('image', '', 701, ?1, ?1, ?2, 'Local App')",
                params!["2026-07-28T00:00:00Z", missing.to_string_lossy()],
            )
            .unwrap();
        // A corrupt observation: count already at 1, but timestamps are
        // garbage. If parsed as UNIX_EPOCH the grace period would appear
        // satisfied and one more scan would delete the item.
        db.conn
            .execute(
                "INSERT INTO stale_item_observations \
                 (item_id, content_hash, item_updated_at, first_missing_at, last_checked_at, \
                  consecutive_missing_count, last_status, last_reason) \
                 SELECT id, content_hash, 'garbage', 'garbage', 'garbage', 1, 'missing', '' \
                 FROM clipboard_items WHERE content_hash = 701",
                [],
            )
            .unwrap();

        // Observation history is ignored by validity and cleanup.
        let candidates = db.find_stale_item_candidates().unwrap().0;
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].observation.is_none());

        let t0 = "2026-07-28T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let mut stats = crate::core::cache_cleanup::CleanupStats {
            scan_complete: true,
            ..crate::core::cache_cleanup::CleanupStats::default()
        };
        crate::core::cache_cleanup::run_stale_scan(&db, t0, None, &mut stats);
        assert_eq!(stats.stale_eligible, 1);
        assert_eq!(stats.stale_items, 1);
        assert_eq!(count_items(&db), 0);
    }

    #[test]
    fn obsolete_observation_count_does_not_gate_stale_cleanup() {
        let (_path, db) = temp_db("stale-corrupt-count");
        let images_dir = crate::core::paths::images_dir();
        let missing = images_dir.join(format!(
            "missing-local-{}-{}.png",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name) \
                 VALUES ('image', '', 702, ?1, ?1, ?2, 'Local App')",
                params!["2026-07-28T00:00:00Z", missing.to_string_lossy()],
            )
            .unwrap();
        // Valid timestamps (already past the grace period) but a corrupt
        // negative count. Cast to u32 would make it huge and instantly
        // satisfy the delete threshold.
        db.conn
            .execute(
                "INSERT INTO stale_item_observations \
                 (item_id, content_hash, item_updated_at, first_missing_at, last_checked_at, \
                  consecutive_missing_count, last_status, last_reason) \
                 SELECT id, content_hash, '2026-07-20T00:00:00Z', '2026-07-20T00:00:00Z', \
                        '2026-07-28T00:00:00Z', -5, 'missing', '' \
                 FROM clipboard_items WHERE content_hash = 702",
                [],
            )
            .unwrap();

        // Legacy observation data has no effect on the shared status.
        let candidates = db.find_stale_item_candidates().unwrap().0;
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].observation.is_none());

        let t0 = "2026-07-28T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();
        let mut stats = crate::core::cache_cleanup::CleanupStats {
            scan_complete: true,
            ..crate::core::cache_cleanup::CleanupStats::default()
        };
        crate::core::cache_cleanup::run_stale_scan(&db, t0, None, &mut stats);
        assert_eq!(stats.stale_eligible, 1);
        assert_eq!(stats.stale_items, 1);
        assert_eq!(count_items(&db), 0);
    }

    #[test]
    fn local_upsert_clears_sync_pending() {
        let (_path, db) = temp_db("upsert-clears-pending");
        let images_dir = crate::core::paths::images_dir();
        let blob = images_dir.join("0000000000000259.jpg");
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, sync_pending) \
                 VALUES ('image', '', 801, ?1, ?1, ?2, 'Local App', 1)",
                params!["2026-07-28T00:00:00Z", blob.to_string_lossy()],
            )
            .unwrap();

        // A local clipboard capture of the same content (same hash) ends the
        // sync-pending state: the item is locally managed again.
        let mut item = ClipboardItem::new_image(0, &blob.to_string_lossy(), 801, 100, 100, None);
        item.source_app_name = "Local App".to_string();
        item.existence_observed_at = "2026-07-28T01:00:00Z".to_string();
        item.updated_at = "2026-07-28T01:00:00Z".parse().unwrap();
        db.upsert(&item).unwrap();

        let pending: i64 = db
            .conn
            .query_row(
                "SELECT sync_pending FROM clipboard_items WHERE content_hash = 801",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(pending, 0);
    }

    #[test]
    fn stale_candidates_skip_rows_with_unparseable_timestamps() {
        let (_path, db) = temp_db("stale-tolerant");
        let images_dir = crate::core::paths::images_dir();
        let missing = images_dir.join(format!(
            "missing-local-{}-{}.png",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        // A normal candidate with evidence.
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, existence_observed_at) \
                 VALUES ('image', '', 401, ?1, ?1, ?2, 'Local App', ?3)",
                params![
                    "2026-07-28T00:00:00Z",
                    missing.to_string_lossy(),
                    "2026-07-28T00:00:00Z"
                ],
            )
            .unwrap();
        // A corrupt row whose updated_at cannot be parsed.
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name) \
                 VALUES ('image', '', 402, ?1, 'not-a-timestamp', ?2, 'Local App')",
                params!["2026-07-28T00:00:00Z", missing.to_string_lossy()],
            )
            .unwrap();

        let (candidates, skipped) = db.find_stale_item_candidates().unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(skipped, 1);
        assert_eq!(candidates[0].content_hash, 401);
    }

    #[test]
    fn stale_cleanup_deletes_missing_local_image_but_keeps_pending_sync_image() {
        let (_path, db) = temp_db("stale-images");
        let images_dir = crate::core::paths::images_dir();
        let local_image = images_dir.join(format!(
            "missing-local-{}-{}.png",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        let synced_image = images_dir.join(format!(
            "missing-synced-{}-{}.png",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        assert!(!local_image.exists());
        assert!(!synced_image.exists());

        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, meta_type) \
                 VALUES ('image', '', 301, ?1, ?1, ?2, 'Local App', '')",
                params![
                    "2026-07-28T00:00:00Z",
                    local_image.to_string_lossy().as_ref()
                ],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, image_path, \
                  source_app_name, meta_type, sync_pending) \
                 VALUES ('image', '', 302, ?1, ?1, ?2, '', '', 1)",
                params![
                    "2026-07-28T00:00:00Z",
                    synced_image.to_string_lossy().as_ref()
                ],
            )
            .unwrap();

        let (candidates, skipped) = db.find_stale_item_candidates().unwrap();
        assert_eq!(candidates.len(), 2);
        assert_eq!(skipped, 0);

        let t0 = "2026-07-28T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap();

        // The local image is stale and deleted immediately; the synced image
        // is protected (PendingSync) and survives.
        let mut stats = crate::core::cache_cleanup::CleanupStats::default();
        crate::core::cache_cleanup::run_stale_scan(&db, t0, None, &mut stats);
        assert_eq!(stats.stale_scanned, 2);
        assert_eq!(stats.stale_protected, 1);
        assert_eq!(stats.stale_items, 1);
        assert!(db.get_by_hash(301).unwrap().is_none());
        assert!(db.get_by_hash(302).unwrap().is_some());
    }

    // ── touch_items (batch usage-time updates) ──────────────────────

    #[test]
    fn touch_items_updates_all_ids_across_chunk_boundaries() {
        let db = Database::open(":memory:").unwrap();
        let old = "2020-01-01T00:00:00Z";
        let mut ids = Vec::with_capacity(1001);
        for i in 0..1001i64 {
            db.conn
                .execute(
                    "INSERT INTO clipboard_items \
                     (content_type, full_text, content_hash, created_at, updated_at, meta_type) \
                     VALUES ('plain_text', ?1, ?2, ?3, ?3, '')",
                    params![format!("item {i}"), i, old],
                )
                .unwrap();
            ids.push(db.conn.last_insert_rowid());
        }

        let now = "2026-08-10T00:00:00Z";
        let affected = db.touch_items(&ids, now).unwrap();
        assert_eq!(affected, 1001);

        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM clipboard_items WHERE updated_at = ?1",
                params![now],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1001);
    }

    #[test]
    fn touch_items_is_atomic_on_failure() {
        let db = Database::open(":memory:").unwrap();
        db.conn
            .execute(
                "INSERT INTO clipboard_items \
                 (content_type, full_text, content_hash, created_at, updated_at, meta_type) \
                 VALUES ('plain_text', 'a', 1, ?1, ?1, ''), \
                        ('plain_text', 'b', 2, ?1, ?1, '')",
                params!["2020-01-01T00:00:00Z"],
            )
            .unwrap();
        db.conn
            .execute_batch(
                "CREATE TRIGGER reject_touch BEFORE UPDATE OF updated_at ON clipboard_items \
                 BEGIN SELECT RAISE(ABORT, 'reject'); END;",
            )
            .unwrap();

        let ids: Vec<i64> = db
            .conn
            .prepare("SELECT id FROM clipboard_items ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(db.touch_items(&ids, "2026-08-10T00:00:00Z").is_err());

        // No partial update: both rows keep the old timestamp.
        let count: i64 = db
            .conn
            .query_row(
                "SELECT COUNT(*) FROM clipboard_items \
                 WHERE updated_at = '2020-01-01T00:00:00Z'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn touch_items_empty_is_noop() {
        let db = Database::open(":memory:").unwrap();
        assert_eq!(db.touch_items(&[], "2026-08-10T00:00:00Z").unwrap(), 0);
    }

    /// The list projection and `html_text::preview_html` must cut the preview at
    /// the same place. The rule is "past half the budget", and `instr` is
    /// 1-based, so a head of exactly half the budget has to stay put on both
    /// sides or a keyword page and the list disagree about the same payload.
    #[test]
    fn list_projection_agrees_with_preview_html_at_the_head_reserve() {
        let (_path, db) = temp_db("list-html-preview-lockstep");
        let limit = LIST_RICH_HTML_LIMIT;
        let sql = format!(
            "SELECT {} FROM clipboard_items WHERE content_hash = ?1",
            list_item_select_columns()
        );

        for head in [limit / 2 - 1, limit / 2, limit / 2 + 1, limit / 2 + 200] {
            let html = format!(
                "{}<!--StartFragment--><p>{}</p>",
                "x".repeat(head),
                "y".repeat(limit)
            );
            db.conn
                .execute(
                    "INSERT INTO clipboard_items (content_type, full_text, content_hash, created_at, updated_at, rich_data) \
                     VALUES ('rich_text', 'body', ?1, '2025-01-01T00:00:00Z', '2025-01-01T00:00:00Z', ?2)",
                    rusqlite::params![head as i64, serde_json::json!({ "html": html }).to_string()],
                )
                .unwrap();

            let projected: String = db
                .conn
                .query_row(&sql, rusqlite::params![head as i64], |row| row.get(7))
                .unwrap();
            let projected = serde_json::from_str::<serde_json::Value>(&projected)
                .unwrap()
                .get("html")
                .and_then(|value| value.as_str())
                .unwrap_or_default()
                .to_string();

            assert_eq!(
                projected,
                crate::core::html_text::preview_html(&html, limit),
                "head of {head} characters"
            );
        }
    }
}
