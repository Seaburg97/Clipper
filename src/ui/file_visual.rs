//! Shared file identity for station cards and copy notifications.
use super::{clipboard_card::cached_file_icon_path, font::fs, theme::ClippiTheme};
use crate::core::file_shelf::Kind;
use gpui::{prelude::*, *};
use std::path::Path;

pub fn label(path: &Path, kind: Kind) -> String {
    if matches!(kind, Kind::Text | Kind::Folder) {
        return kind.label().into();
    }
    match path
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
    {
        Some(extension) => format!("{} · {}", extension.to_uppercase(), kind.label()),
        None => kind.label().into(),
    }
}

pub fn icon(path: &Path, kind: Kind, theme: &ClippiTheme, size: f32) -> AnyElement {
    if kind != Kind::Text {
        if let Some(icon) = cached_file_icon_path(&path.to_string_lossy(), kind == Kind::Folder) {
            return img(icon)
                .size(px(size))
                .flex_shrink_0()
                .object_fit(ObjectFit::Contain)
                .into_any_element();
        }
    }
    let glyph = match kind {
        Kind::Folder => "\u{e60f}",
        Kind::Text => "\u{e606}",
        Kind::Image => "\u{e626}",
        _ => "\u{e68a}",
    };
    div()
        .size(px(size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .font_family("iconfont")
        .text_size(fs(size * 0.75))
        .text_color(theme.accent)
        .child(glyph)
        .into_any_element()
}
