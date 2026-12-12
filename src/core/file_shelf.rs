//! Local file references, deliberately separate from clipboard history and sync.
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

static GENERATED_IO: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn preview_guard(card: &Card, cache: &Path) -> Result<std::sync::MutexGuard<'static, ()>, String> {
    let guard = GENERATED_IO.lock().map_err(|_| "预览缓存不可用")?;
    if cache
        .file_name()
        .is_some_and(|name| name == "file_shelf_previews")
    {
        let index = cache
            .parent()
            .ok_or("缓存位置不可用")?
            .join("local_file_shelf.json");
        if !Shelf::load(&index)?
            .cards
            .iter()
            .any(|entry| entry.id == card.id)
        {
            return Err("卡片已移除".into());
        }
    }
    Ok(guard)
}

/// Remove only our named generated files, never source files or clipboard images.
/// Read the saved index again so cleanup never uses a stale view snapshot.
pub fn cleanup_generated(index: &Path) -> Result<usize, String> {
    let _guard = GENERATED_IO.lock().map_err(|_| "缓存清理不可用")?;
    if !index.is_file() {
        return Ok(0);
    }
    let shelf = Shelf::load(index)?;
    let root = index.parent().ok_or("卡片库目录不可用")?;
    let root = fs::canonicalize(root).map_err(|e| e.to_string())?;
    let referenced: std::collections::HashSet<_> = shelf
        .cards
        .iter()
        .filter_map(|card| fs::canonicalize(&card.path).ok())
        .collect();
    let ids: std::collections::HashSet<_> =
        shelf.cards.iter().map(|card| card.id.as_str()).collect();
    let mut count = 0;
    for (directory, text) in [("file_shelf_texts", true), ("file_shelf_previews", false)] {
        let folder = root.join(directory);
        if !folder.exists() {
            continue;
        }
        // Refuse redirected directories, including junctions outside the data folder.
        if fs::canonicalize(&folder).map_err(|e| e.to_string())? != folder {
            continue;
        }
        for entry in fs::read_dir(&folder).map_err(|e| e.to_string())? {
            let entry = entry.map_err(|e| e.to_string())?;
            if !entry.file_type().map_err(|e| e.to_string())?.is_file() {
                continue;
            }
            let path = entry.path();
            if referenced.contains(&fs::canonicalize(&path).map_err(|e| e.to_string())?) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let orphan = if text {
                name.strip_prefix("文本-")
                    .and_then(|value| value.strip_suffix(".txt"))
                    .is_some_and(|hash| {
                        hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
            } else {
                let owner = name
                    .strip_prefix("media-")
                    .and_then(|value| value.strip_suffix(".html"))
                    .or_else(|| {
                        name.strip_suffix(".png")
                            .and_then(|value| value.rsplit_once('-'))
                            .filter(|(_, stamp)| {
                                !stamp.is_empty() && stamp.bytes().all(|byte| byte.is_ascii_digit())
                            })
                            .map(|(id, _)| id)
                    });
                owner.is_some_and(|id| uuid::Uuid::parse_str(id).is_ok() && !ids.contains(id))
            };
            if orphan {
                fs::remove_file(&path).map_err(|e| format!("清理 {} 失败：{e}", path.display()))?;
                count += 1;
            }
        }
    }
    Ok(count)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Text,
    Folder,
    Image,
    Audio,
    Video,
    Document,
    Other,
}
impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "文本",
            Self::Folder => "文件夹",
            Self::Image => "图片",
            Self::Audio => "音频",
            Self::Video => "视频",
            Self::Document => "文档",
            Self::Other => "文件",
        }
    }
}
pub fn classify(path: &Path, directory: bool) -> Kind {
    if directory {
        return Kind::Folder;
    }
    match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "tif" | "tiff" | "ico" => Kind::Image,
        "mp3" | "wav" | "flac" | "ogg" | "m4a" | "aac" | "wma" | "opus" => Kind::Audio,
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" | "m4v" => Kind::Video,
        "pdf" | "doc" | "docx" | "dot" | "dotx" | "xls" | "xlsx" | "xltx" | "ppt" | "pptx"
        | "txt" | "md" | "csv" | "rtf" | "json" | "log" => Kind::Document,
        _ => Kind::Other,
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Card {
    pub id: String,
    pub path: PathBuf,
    pub name: String,
    pub kind: Kind,
    pub pinned: bool,
}
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Shelf {
    pub cards: Vec<Card>,
}
impl Shelf {
    pub fn load(path: &Path) -> Result<Self, String> {
        match fs::read(path) {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|e| format!("卡片库读取失败，原数据未改动：{e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("卡片库读取失败：{e}")),
        }
    }
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let parent = path.parent().ok_or("卡片库目录无效")?;
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut temp, self).map_err(|e| e.to_string())?;
        temp.flush().map_err(|e| e.to_string())?;
        temp.as_file().sync_all().map_err(|e| e.to_string())?;
        temp.persist(path)
            .map_err(|e| format!("卡片库保存失败：{e}"))?;
        Ok(())
    }
    pub fn add(&mut self, paths: &[PathBuf]) -> (usize, Vec<String>) {
        let mut added = 0;
        let mut errors = Vec::new();
        for path in paths {
            let result = (|| -> Result<(), String> {
                let canonical =
                    fs::canonicalize(path).map_err(|e| format!("{}：{e}", path.display()))?;
                if self
                    .cards
                    .iter()
                    .any(|c| fs::canonicalize(&c.path).unwrap_or(c.path.clone()) == canonical)
                {
                    return Ok(());
                }
                let meta = fs::metadata(path).map_err(|e| e.to_string())?;
                if !meta.is_file() && !meta.is_dir() {
                    return Err("仅支持普通文件与文件夹".into());
                }
                let path = std::path::absolute(path).map_err(|e| e.to_string())?;
                self.cards.push(Card {
                    id: uuid::Uuid::new_v4().to_string(),
                    name: path
                        .file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned(),
                    kind: classify(&path, meta.is_dir()),
                    path,
                    pinned: false,
                });
                added += 1;
                Ok(())
            })();
            if let Err(e) = result {
                errors.push(e);
            }
        }
        (added, errors)
    }
    pub fn remove_many(&mut self, ids: &std::collections::HashSet<String>) {
        self.cards.retain(|card| !ids.contains(&card.id));
    }
    pub fn add_text(&mut self, text: &str, directory: &Path) -> Result<bool, String> {
        use sha2::{Digest, Sha256};
        if text.trim().is_empty() {
            return Err("拖入的文本为空".into());
        }
        if text.len() > 8 * 1024 * 1024 {
            return Err("文本超过 8 MB，未保存".into());
        }
        fs::create_dir_all(directory).map_err(|e| e.to_string())?;
        let digest = format!("{:x}", Sha256::digest(text.as_bytes()));
        let path = directory.join(format!("文本-{}.txt", &digest[..16]));
        if self.cards.iter().any(|c| c.path == path) {
            return Ok(false);
        }
        let mut temp = tempfile::NamedTempFile::new_in(directory).map_err(|e| e.to_string())?;
        temp.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
        temp.persist(&path).map_err(|e| e.to_string())?;
        let name: String = text
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("文本")
            .trim()
            .chars()
            .take(40)
            .collect();
        self.cards.push(Card {
            id: uuid::Uuid::new_v4().to_string(),
            path,
            name,
            kind: Kind::Text,
            pinned: false,
        });
        Ok(true)
    }
}

pub enum Preview {
    Image(PathBuf),
    Text(String),
    Folder,
    Media,
    Info,
}
pub fn preview(card: &Card, cache: &Path) -> Result<Preview, String> {
    let _guard = preview_guard(card, cache)?;
    let metadata =
        fs::metadata(&card.path).map_err(|e| format!("原文件不可用（可能已移动或删除）：{e}"))?;
    if metadata.is_dir() {
        return Ok(Preview::Folder);
    }
    match card.kind {
        Kind::Image => {
            fs::create_dir_all(cache).map_err(|e| e.to_string())?;
            let mut reader = image::ImageReader::open(&card.path).map_err(|e| e.to_string())?;
            let mut limits = image::Limits::default();
            limits.max_alloc = Some(256 * 1024 * 1024);
            reader.limits(limits);
            let image = reader
                .decode()
                .map_err(|e| format!("图片预览失败：{e}"))?
                .thumbnail(320, 220);
            let stamp = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = cache.join(format!("{}-{stamp}.png", card.id));
            image.save(&path).map_err(|e| e.to_string())?;
            if let Ok(entries) = fs::read_dir(cache) {
                for entry in entries.flatten() {
                    let old_path = entry.path();
                    if old_path != path
                        && entry.file_type().is_ok_and(|kind| kind.is_file())
                        && entry
                            .file_name()
                            .to_string_lossy()
                            .starts_with(&format!("{}-", card.id))
                        && old_path
                            .extension()
                            .is_some_and(|extension| extension == "png")
                    {
                        let _ = fs::remove_file(old_path);
                    }
                }
            }
            Ok(Preview::Image(path))
        }
        Kind::Audio | Kind::Video => Ok(Preview::Media),
        _ => {
            let ext = card
                .path
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                ext.as_str(),
                "txt" | "md" | "csv" | "json" | "log" | "toml" | "yaml" | "yml" | "rs"
            ) {
                const PREVIEW_BYTES: u64 = 4096;
                const PREVIEW_CHARS: usize = 240;
                const PREVIEW_LINES: usize = 4;
                let mut bytes = Vec::new();
                fs::File::open(&card.path)
                    .map_err(|e| e.to_string())?
                    .take(PREVIEW_BYTES)
                    .read_to_end(&mut bytes)
                    .map_err(|e| e.to_string())?;
                let partial_read = metadata.len() > bytes.len() as u64;
                let text = match std::str::from_utf8(&bytes) {
                    Ok(text) => std::borrow::Cow::Borrowed(text),
                    Err(error) if partial_read && error.error_len().is_none() => {
                        String::from_utf8_lossy(&bytes[..error.valid_up_to()])
                    }
                    Err(_) => encoding_rs::GBK.decode(&bytes).0,
                };
                let mut lines = text.trim_start_matches('\u{feff}').lines();
                let leading_lines = lines.by_ref().take(PREVIEW_LINES).collect::<Vec<_>>().join("\n");
                let mut chars = leading_lines.chars();
                let mut summary: String = chars.by_ref().take(PREVIEW_CHARS).collect();
                if chars.next().is_some() || lines.next().is_some() || partial_read {
                    summary.truncate(summary.trim_end().len());
                    summary.push('…');
                }
                Ok(Preview::Text(summary))
            } else {
                Ok(Preview::Info)
            }
        }
    }
}

/// Local browser playback: uses a file URL, never uploads media or invokes a shell command.
#[allow(dead_code)] // Retained for a future in-app media preview action.
pub fn media_preview(card: &Card, cache: &Path) -> Result<PathBuf, String> {
    let _guard = preview_guard(card, cache)?;
    if !card.path.is_file() {
        return Err("原文件不可用".into());
    }
    fs::create_dir_all(cache).map_err(|e| e.to_string())?;
    let path = fs::canonicalize(&card.path).map_err(|e| e.to_string())?;
    let source = url::Url::from_file_path(&path)
        .map_err(|_| "无法生成本地文件地址")?
        .to_string();
    let escape = |s: &str| {
        s.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
            .replace('\'', "&#39;")
    };
    let tag = if card.kind == Kind::Audio {
        "audio"
    } else {
        "video"
    };
    let html = format!("<!doctype html><meta charset=utf-8><meta http-equiv=Content-Security-Policy content=\"default-src 'none'; media-src file:; style-src 'unsafe-inline'\"><title>{}</title><style>body{{background:#171b24;color:#eee;font:16px system-ui;padding:32px}}video{{max-width:100%;max-height:75vh}}audio{{width:100%}}</style><h2>{}</h2><{tag} controls src=\"{}\"></{tag}><p>仅在本机播放；若浏览器不支持此编码，请使用默认程序打开。</p>", escape(&card.name), escape(&card.name), escape(&source));
    let output = cache.join(format!("media-{}.html", card.id));
    fs::write(&output, html).map_err(|e| e.to_string())?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cleanup_removes_generated_orphans_but_keeps_live_cards_and_originals() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("local_file_shelf.json");
        let texts = root.path().join("file_shelf_texts");
        let cache = root.path().join("file_shelf_previews");
        fs::create_dir_all(&cache).unwrap();
        let original = root.path().join("原图.png");
        fs::write(&original, "original image").unwrap();
        let mut shelf = Shelf::default();
        shelf.add_text("这份文字属于卡片", &texts).unwrap();
        let text = shelf.cards[0].path.clone();
        shelf.add(&[original.clone()]);
        let thumbnail = cache.join(format!("{}-123.png", shelf.cards[1].id));
        fs::write(&thumbnail, "thumbnail").unwrap();
        let unrelated = texts.join("自己保存的资料.txt");
        fs::write(&unrelated, "keep").unwrap();
        let images = root.path().join("images");
        fs::create_dir(&images).unwrap();
        let history = images.join("clipboard.png");
        fs::write(&history, "history").unwrap();
        shelf.save(&index).unwrap();
        assert_eq!(cleanup_generated(&index).unwrap(), 0);
        assert!(text.exists() && thumbnail.exists());
        shelf.cards.clear();
        shelf.save(&index).unwrap();
        assert_eq!(cleanup_generated(&index).unwrap(), 2);
        assert!(!text.exists() && !thumbnail.exists());
        assert!(original.exists() && unrelated.exists() && history.exists());
    }
    #[test]
    fn corrupt_index_never_triggers_generated_file_deletion() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("local_file_shelf.json");
        let texts = root.path().join("file_shelf_texts");
        let mut shelf = Shelf::default();
        shelf.add_text("保留这份内容", &texts).unwrap();
        fs::write(&index, "broken").unwrap();
        assert!(cleanup_generated(&index).is_err());
        assert!(shelf.cards[0].path.exists());
    }
    #[test]
    fn removed_card_cannot_recreate_its_preview_after_cleanup() {
        let root = tempfile::tempdir().unwrap();
        let index = root.path().join("local_file_shelf.json");
        let cache = root.path().join("file_shelf_previews");
        let original = root.path().join("原图.png");
        fs::write(&original, "original").unwrap();
        let mut shelf = Shelf::default();
        shelf.add(&[original.clone()]);
        let card = shelf.cards[0].clone();
        shelf.remove_many(&std::collections::HashSet::from([card.id.clone()]));
        shelf.save(&index).unwrap();
        assert!(preview(&card, &cache).err().unwrap().contains("已移除"));
        assert!(!cache.exists());
        assert!(original.exists());
    }
    #[test]
    fn dragged_text_is_a_persistent_unicode_card() {
        let dir = tempfile::tempdir().unwrap();
        let mut shelf = Shelf::default();
        let text = "合同说明\r\n保留中文与换行 😀\n".repeat(300) + "末尾标记";
        assert!(shelf.add_text(&text, dir.path()).unwrap());
        assert!(!shelf.add_text(&text, dir.path()).unwrap());
        assert_eq!(shelf.cards[0].kind, Kind::Text);
        assert_eq!(fs::read_to_string(&shelf.cards[0].path).unwrap(), text);
        let index = dir.path().join("cards.json");
        shelf.save(&index).unwrap();
        let loaded = Shelf::load(&index).unwrap();
        assert_eq!(loaded.cards.len(), 1);
        assert_eq!(loaded.cards[0].kind, Kind::Text);
        assert!(matches!(
            preview(&loaded.cards[0], dir.path()).unwrap(),
            Preview::Text(_)
        ));
        assert!(shelf.add_text("   ", dir.path()).is_err());
    }
    #[test]
    fn local_cards_survive_restart_and_removal_keeps_originals() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("合同模板.txt");
        fs::write(&file, "示例内容").unwrap();
        let folder = dir.path().join("项目资料");
        fs::create_dir(&folder).unwrap();
        let mut shelf = Shelf::default();
        assert_eq!(
            shelf.add(&[file.clone(), folder.clone(), file.clone()]).0,
            2
        );
        let path = dir.path().join("shelf.json");
        shelf.save(&path).unwrap();
        let mut loaded = Shelf::load(&path).unwrap();
        assert_eq!(loaded.cards.len(), 2);
        assert_eq!(loaded.cards[1].kind, Kind::Folder);
        let id = loaded.cards[0].id.clone();
        loaded.remove_many(&std::collections::HashSet::from([id.clone()]));
        loaded.save(&path).unwrap();
        assert_eq!(Shelf::load(&path).unwrap().cards.len(), 1);
        assert!(file.is_file());
        assert!(folder.is_dir());
        fs::write(&path, "broken").unwrap();
        assert!(Shelf::load(&path).is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), "broken");
    }
    #[test]
    fn previews_are_bounded_and_media_paths_are_escaped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("报价单.txt");
        fs::write(&path, vec![b'a'; 100_000]).unwrap();
        let mut shelf = Shelf::default();
        shelf.add(&[path]);
        match preview(&shelf.cards[0], dir.path()).unwrap() {
            Preview::Text(t) => assert_eq!(t, "a".repeat(240) + "…"),
            _ => panic!(),
        }
        let path = dir.path().join("a&b.mp4");
        fs::write(&path, []).unwrap();
        shelf.add(&[path]);
        let html = fs::read_to_string(media_preview(&shelf.cards[1], dir.path()).unwrap()).unwrap();
        assert!(html.contains("<video controls"));
        assert!(html.contains("a&amp;b.mp4"));
        assert!(!html.contains("https://"));
        assert_eq!(classify(Path::new("clip.MP3"), false), Kind::Audio);
    }
}
