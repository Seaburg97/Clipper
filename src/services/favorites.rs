//! Explicit favorites imports; file operations stay off the GPUI thread.
use crate::{
    core::types::{ClipboardItem, ContentType, FileData, FileInfo},
    platform::station_drop::Payload,
};
use std::{
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
};

fn remove_extended_windows_prefix(path: &str) -> String {
    if let Some(unc_path) = path.strip_prefix("\\\\?\\UNC\\") {
        format!("\\\\{unc_path}")
    } else {
        path.strip_prefix("\\\\?\\").unwrap_or(path).to_owned()
    }
}

/// Classification is local; saving never waits for a web request.
pub(crate) fn classify_bookmark(item: &mut ClipboardItem) {
    if item.meta_type == "path" {
        item.full_text = remove_extended_windows_prefix(&item.full_text);
        return;
    }
    if matches!(
        item.content_type,
        ContentType::PlainText | ContentType::RichText
    ) {
        if let Ok(url) = url::Url::parse(item.full_text.trim()) {
            if matches!(url.scheme(), "http" | "https") && url.host_str().is_some() {
                item.meta_type = "link".into();
            }
        }
    }
}

pub(crate) fn fill_bookmark_title(url: &str, hash: u64, db_path: &str) -> bool {
    let path = crate::core::paths::resolve_db_path(db_path);
    let Ok(db) = crate::core::db::Database::open(&path.to_string_lossy()) else {
        return false;
    };
    let Ok(Some(item)) = db.get_by_hash(hash) else {
        return false;
    };
    if !item.is_favorite {
        return false;
    }
    let rich = crate::core::types::RichData::from_json(&item.rich_data);
    if !item.note.is_empty()
        && rich
            .page_title
            .as_deref()
            .is_some_and(|title| !title.is_empty())
    {
        return false;
    }
    let title = rich
        .page_title
        .filter(|title| !title.is_empty())
        .or_else(|| crate::services::url_title::fetch_page_title(url));
    title.is_some_and(|title| db.fill_favorite_title(hash, &title).unwrap_or(false))
}

pub fn prepare(payload: Payload, images: &Path) -> Result<Vec<ClipboardItem>, String> {
    match payload {
        Payload::Text(text) => {
            if text.trim().is_empty() {
                return Err("没有可收藏的文字".into());
            }
            Ok(vec![ClipboardItem::new_text(
                0,
                &text,
                ContentType::PlainText,
                None,
                None,
            )])
        }
        Payload::Paths(paths) => paths
            .into_iter()
            .map(|path| prepare_path(path, images))
            .collect(),
    }
}
fn prepare_path(path: PathBuf, images: &Path) -> Result<ClipboardItem, String> {
    let path = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
    let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    if metadata.is_file() && crate::core::types::is_image_extension(&path.to_string_lossy()) {
        let mut reader = image::ImageReader::open(&path).map_err(|error| error.to_string())?;
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(256 * 1024 * 1024);
        reader.limits(limits);
        let image = reader.decode().map_err(|error| error.to_string())?;
        image.to_rgba8().as_raw().hash(&mut hash);
        let hash = hash.finish();
        std::fs::create_dir_all(images).map_err(|error| error.to_string())?;
        let output = images.join(format!("{hash:016x}.png"));
        if !output.exists() {
            let temporary = tempfile::Builder::new()
                .suffix(".png")
                .tempfile_in(images)
                .map_err(|error| error.to_string())?;
            image
                .save_with_format(temporary.path(), image::ImageFormat::Png)
                .map_err(|error| error.to_string())?;
            temporary
                .persist(&output)
                .map_err(|error| error.to_string())?;
        }
        return Ok(ClipboardItem::new_image(
            0,
            &output.to_string_lossy(),
            hash,
            image.width(),
            image.height(),
            None,
        ));
    }
    path.hash(&mut hash);
    let file = FileInfo {
        name: path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned(),
        path: remove_extended_windows_prefix(&path.to_string_lossy()),
        is_dir: metadata.is_dir(),
    };
    Ok(ClipboardItem::new_file(
        0,
        &FileData {
            files: vec![file],
            ..Default::default()
        },
        hash.finish(),
        None,
        metadata.len() as i64,
    ))
}

#[cfg(target_os = "windows")]
pub fn current_folder(target: isize, _images: &Path) -> Result<Vec<ClipboardItem>, String> {
    use std::os::windows::process::CommandExt;
    let script = format!(
        "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new(); $s=New-Object -ComObject Shell.Application; $windows=@($s.Windows()); $w=$windows | Where-Object {{[long]$_.HWND -eq {target}}} | Select-Object -First 1; if($null -eq $w){{$w=$windows | Where-Object {{ try {{ $_.FullName -match '(^|\\\\)explorer\\.exe$' -and $_.Document.Folder.Self.Path }} catch {{ $false }} }} | Select-Object -First 1}}; if($null -eq $w){{throw '没有找到可用的资源管理器文件夹'}}; $w.Document.Folder.Self.Path"
    );
    let result = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(0x08000000)
        .output()
        .map_err(|error| error.to_string())?;
    if !result.status.success() {
        return Err("请先打开需要收藏的资源管理器文件夹".into());
    }
    let path = String::from_utf8_lossy(&result.stdout)
        .trim()
        .trim_start_matches('\u{feff}')
        .to_owned();
    let folder = std::fs::canonicalize(&path).map_err(|error| error.to_string())?;
    // Store Explorer folders as plain-text path bookmarks. FileData entries
    // are grouped under the file category even when tagged with meta_type=path.
    use std::hash::{Hash, Hasher};
    let mut hash = std::collections::hash_map::DefaultHasher::new();
    "favorite-folder".hash(&mut hash);
    folder.hash(&mut hash);
    let path = remove_extended_windows_prefix(&folder.to_string_lossy());
    let mut item = ClipboardItem::new_text(0, &path, ContentType::PlainText, None, None);
    item.content_hash = hash.finish();
    item.meta_type = "path".into();
    Ok(vec![item])
}
#[cfg(not(target_os = "windows"))]
pub fn current_folder(_: isize, _: &Path) -> Result<Vec<ClipboardItem>, String> {
    Err("当前平台不支持读取资源管理器".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_extended_windows_path_prefixes() {
        assert_eq!(
            remove_extended_windows_prefix("\\\\?\\C:\\Users\\Admin"),
            "C:\\Users\\Admin"
        );
        assert_eq!(
            remove_extended_windows_prefix("\\\\?\\UNC\\server\\share"),
            "\\\\server\\share"
        );
    }

    #[test]
    fn imports_text_files_folders_and_owned_image_copies() {
        let root = tempfile::tempdir().unwrap();
        let image_path = root.path().join("原图.png");
        image::RgbaImage::new(2, 3).save(&image_path).unwrap();
        let document = root.path().join("合同.txt");
        std::fs::write(&document, "合同").unwrap();
        let folder = root.path().join("资料");
        std::fs::create_dir(&folder).unwrap();
        let images = root.path().join("images");
        let items = prepare(
            Payload::Paths(vec![image_path.clone(), document, folder]),
            &images,
        )
        .unwrap();
        assert_eq!(items[0].content_type, ContentType::Image);
        assert_eq!((items[0].image_width, items[0].image_height), (2, 3));
        assert!(Path::new(&items[0].image_path).starts_with(&images));
        assert!(image_path.exists());
        assert_eq!(items[1].content_type, ContentType::File);
        assert!(FileData::from_json(&items[2].file_data).files[0].is_dir);
        let text = prepare(Payload::Text("中文\n第二行".into()), &images).unwrap();
        assert_eq!(text[0].full_text, "中文\n第二行");
    }
}
