//! Extensible filter system for clipboard items
//!
//! Each filter dimension (type, keyword, favorites, etc.) is a separate field.
//! --- Multiple filters combine with AND logic. ---

/// Built-in content type filter keys, in default display order.
/// New entries added here will automatically appear in the user's type filter
/// config on the next settings load (appended at the end, visible by default).
pub const BUILTIN_TYPE_KEYS: &[&str] = &[
    "rich_text",
    "image",
    "file",
    "link",
    "path",
    "color",
    "contact",
];

/// Semantic meta_type values that are excluded from the plain_text filter
/// because they are shown under specialised type filters (contact, link,
/// path, color) instead.  When adding a new subtype, update this list AND
/// the `"contact"` branch in `db_where()`.
const SUBTYPE_EXCLUDE_FROM_PLAIN_TEXT: &[&str] =
    &["email", "phone", "secret", "link", "path", "color"];

/// Tokenization lives in `core::search` — the single source of truth shared
/// with the transfer-station search and the highlight renderer.
pub use crate::core::search::split_keyword_terms;

/// Unified filter state for clipboard queries.
///
/// All active dimensions combine with AND logic.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClipboardFilters {
    /// None means all types; otherwise exactly one type is selected.
    content_type: Option<String>,
    /// None means all sources; otherwise exactly one application is selected.
    source_app: Option<String>,
    /// Keyword search: None = no filter, Some = LIKE %keyword% on searchable_text
    keyword: Option<String>,
    /// Favorites filter: true = show only favorites
    favorites_only: bool,
    /// Hotkey filter: true = show only items with a custom hotkey
    hotkeys_only: bool,
}

impl ClipboardFilters {
    pub fn favorites() -> Self {
        Self {
            favorites_only: true,
            ..Self::default()
        }
    }
    pub fn set_source_app(&mut self, name: Option<&str>) {
        self.source_app = name
            .filter(|name| !name.trim().is_empty())
            .map(str::to_owned);
    }

    pub fn is_source_app_active(&self, name: &str) -> bool {
        self.source_app.as_deref() == Some(name)
    }

    pub fn has_source_app_filter(&self) -> bool {
        self.source_app.is_some()
    }

    pub fn clear_source_apps(&mut self) {
        self.source_app = None;
    }

    pub fn select_type(&mut self, type_name: Option<&str>) {
        self.content_type = type_name.map(str::to_owned);
    }

    pub fn remove_type(&mut self, type_name: &str) {
        if self.is_type_active(Some(type_name)) {
            self.select_type(None);
        }
    }

    /// Set keyword search filter
    pub fn set_keyword(&mut self, keyword: &str) {
        let keyword = keyword.trim();
        self.keyword = if keyword.is_empty() {
            None
        } else {
            Some(keyword.to_string())
        };
    }

    /// Toggle favorites-only filter
    pub fn toggle_favorites_only(&mut self) {
        self.favorites_only = !self.favorites_only;
    }

    /// Toggle hotkeys-only filter
    pub fn toggle_hotkeys_only(&mut self) {
        self.hotkeys_only = !self.hotkeys_only;
    }

    /// Clear the hotkeys-only filter (keeps other filter dimensions)
    pub fn clear_hotkeys_only(&mut self) {
        self.hotkeys_only = false;
    }

    /// Check if a specific type filter is active
    pub fn is_type_active(&self, type_name: Option<&str>) -> bool {
        self.content_type.as_deref() == type_name
    }

    /// Check if favorites filter is active
    pub fn is_favorites_active(&self) -> bool {
        self.favorites_only
    }

    /// Check if hotkeys filter is active
    pub fn is_hotkeys_active(&self) -> bool {
        self.hotkeys_only
    }

    /// Get parsed keyword terms.
    pub fn keyword_terms(&self) -> Vec<String> {
        self.keyword
            .as_deref()
            .map(split_keyword_terms)
            .unwrap_or_default()
    }

    /// Whether a keyword filter is active.
    pub fn has_keyword(&self) -> bool {
        self.keyword.is_some()
    }

    /// Build SQL WHERE clause and params for database queries.
    /// Returns (sql_fragment, params) where sql_fragment may be empty string if no filters.
    pub fn db_where(&self) -> (String, Vec<rusqlite::types::Value>) {
        let mut conditions = Vec::new();
        let mut params = Vec::new();

        if let Some(name) = &self.source_app {
            conditions.push("source_app_name = ?".to_string());
            params.push(rusqlite::types::Value::Text(name.clone()));
        }

        // --- Favorites filter ---
        if self.favorites_only {
            conditions.push("is_favorite = 1".to_string());
        }

        // --- Custom hotkey filter ---
        if self.hotkeys_only {
            conditions.push("custom_hotkey <> ''".to_string());
        }

        match self.content_type.as_deref() {
            Some("rich_text" | "plain_text") => {
                let excluded = SUBTYPE_EXCLUDE_FROM_PLAIN_TEXT
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(",");
                conditions.push(format!(
                    "(content_type = 'rich_text' OR (content_type = 'plain_text' AND meta_type NOT IN ({excluded})))"
                ));
            }
            Some(key @ ("image" | "file")) => conditions.push(format!("content_type = '{key}'")),
            Some(key @ ("link" | "path" | "color")) => conditions.push(format!("meta_type = '{key}'")),
            Some("contact") => conditions.push("meta_type IN ('email','phone','secret')".into()),
            _ => {}
        }

        // Keyword matching is handled in AppState after DB loading so pinyin,
        // rich text, OCR/QR text, and tag names all share one matching path.

        if conditions.is_empty() {
            (String::new(), params)
        } else {
            (format!("WHERE {}", conditions.join(" AND ")), params)
        }
    }
}

/// In-memory counterpart of the main clipboard's type predicates.
pub(crate) fn matches_type(item: &crate::core::types::ClipboardItem, key: &str) -> bool {
    use crate::core::types::ContentType;
    match key {
        "rich_text" | "plain_text" => {
            item.content_type == ContentType::RichText
                || (item.content_type == ContentType::PlainText
                    && !SUBTYPE_EXCLUDE_FROM_PLAIN_TEXT.contains(&item.meta_type.as_str()))
        }
        "image" => item.content_type == ContentType::Image,
        "file" => item.content_type == ContentType::File,
        "link" | "path" | "color" => item.meta_type == key,
        "contact" => matches!(item.meta_type.as_str(), "email" | "phone" | "secret"),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn selecting_a_type_replaces_the_previous_type() {
        let mut filters = ClipboardFilters::default();
        assert!(filters.is_type_active(None));
        assert!(filters.db_where().0.is_empty());
        filters.select_type(Some("image"));
        filters.select_type(Some("file"));
        filters.select_type(Some("file"));
        assert!(!filters.is_type_active(Some("image")));
        assert!(filters.is_type_active(Some("file")));
        assert_eq!(filters.db_where().0, "WHERE content_type = 'file'");
        filters.select_type(None);
        assert!(filters.is_type_active(None));
        assert!(filters.db_where().0.is_empty());
    }
    use super::ClipboardFilters;
    use crate::core::search::split_keyword_terms;

    #[test]
    fn keyword_terms_split_on_whitespace_and_deduplicate() {
        assert_eq!(
            split_keyword_terms("  railway   order railway\tseat  "),
            vec!["railway", "order", "seat"]
        );
    }

    #[test]
    fn blank_keyword_clears_filter() {
        let mut filters = ClipboardFilters::default();
        filters.set_keyword("   ");

        assert!(!filters.has_keyword());
        assert!(filters.keyword_terms().is_empty());
    }

    #[test]
    fn hotkeys_filter_matches_items_with_custom_hotkeys() {
        let mut filters = ClipboardFilters::default();
        filters.toggle_hotkeys_only();

        let (where_sql, params) = filters.db_where();
        assert!(where_sql.contains("custom_hotkey <> ''"));
        assert!(params.is_empty());
        assert!(filters.is_hotkeys_active());
    }

    #[test]
    fn contact_filter_includes_secret_items() {
        let mut filters = ClipboardFilters::default();
        filters.select_type(Some("contact"));

        let (where_sql, params) = filters.db_where();
        assert!(where_sql.contains("meta_type IN ('email','phone','secret')"));
        assert!(params.is_empty());
    }

    #[test]
    fn plain_text_filter_excludes_secret_items() {
        let mut filters = ClipboardFilters::default();
        filters.select_type(Some("plain_text"));

        let (where_sql, params) = filters.db_where();
        assert!(where_sql.contains("'secret'"));
        assert!(params.is_empty());
    }
    #[test]

    fn file_filter_only_matches_clipboard_file_items() {
        let mut filters = ClipboardFilters::default();
        filters.select_type(Some("file"));

        let (where_sql, params) = filters.db_where();
        assert!(where_sql.contains("content_type = 'file'"));
        assert!(!where_sql.contains("meta_type = 'path'"));
        assert!(params.is_empty());
    }

    #[test]
    fn path_filter_matches_all_path_text_items() {
        let mut filters = ClipboardFilters::default();
        filters.select_type(Some("path"));

        let (where_sql, params) = filters.db_where();
        assert!(where_sql.contains("meta_type = 'path'"));
        assert!(!where_sql.contains("content_type = 'file'"));
        assert!(params.is_empty());
    }
}
