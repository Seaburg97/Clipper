//! Optional cleanup shared by capture and paste paths.
use super::types::{ClipboardItem, ContentType};
use std::hash::{Hash, Hasher};

pub(crate) fn remove_blank_lines(item: &mut ClipboardItem) -> bool {
    if !matches!(
        item.content_type,
        ContentType::PlainText | ContentType::RichText
    ) {
        return false;
    }
    let lines: Vec<&str> = item
        .full_text
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    if !lines.iter().any(|line| line.trim().is_empty()) {
        return false;
    }
    let separator = if item.full_text.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let text = lines
        .into_iter()
        .filter(|line| !line.trim().is_empty())
        .collect::<Vec<_>>()
        .join(separator);
    if text == item.full_text {
        return false;
    }
    item.full_text = text;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    item.full_text.hash(&mut hash);
    item.content_hash = hash.finish();
    item.size = item.full_text.len() as i64;
    item.content_type = ContentType::PlainText;
    item.rich_data.clear();
    if matches!(item.meta_type.as_str(), "html" | "rtf") {
        item.meta_type.clear();
    }
    true
}
