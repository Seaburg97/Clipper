//! Window targets shared by command-line launching and the local instance bridge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    Resume,
    OpenFile(String),
    Main,
    Station,
    Favorites,
    PastePlain,
    ContinuousPaste,
    Item(i64),
    CaptureUrl(String),
}

impl Target {
    pub fn wire(&self) -> String {
        match self {
            Self::Resume => "CLIPPI/1 resume\n".into(),
            Self::OpenFile(path) => {
                use base64::Engine;
                let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path.as_bytes());
                format!("CLIPPI/1 open-file {encoded}\n")
            }
            Self::Main => "CLIPPI/1 main\n".into(),
            Self::Station => "CLIPPI/1 station\n".into(),
            Self::Favorites => "CLIPPI/1 favorites\n".into(),
            Self::PastePlain => "CLIPPI/1 paste-plain\n".into(),
            Self::ContinuousPaste => "CLIPPI/1 continuous-paste\n".into(),
            Self::Item(id) => format!("CLIPPI/1 item {id}\n"),
            Self::CaptureUrl(url) => {
                use base64::Engine;
                let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(url);
                format!("CLIPPI/1 capture-url {encoded}\n")
            }
        }
    }

    pub fn from_wire(value: &str) -> Option<Self> {
        match value {
            "CLIPPI/1 resume\n" => return Some(Self::Resume),
            "CLIPPI/1 main\n" => return Some(Self::Main),
            "CLIPPI/1 station\n" => return Some(Self::Station),
            "CLIPPI/1 favorites\n" => return Some(Self::Favorites),
            "CLIPPI/1 paste-plain\n" => return Some(Self::PastePlain),
            "CLIPPI/1 continuous-paste\n" => return Some(Self::ContinuousPaste),
            _ => {}
        }
        if let Some(id) = value.strip_prefix("CLIPPI/1 item ").and_then(|s| s.strip_suffix('\n')) {
            return parse_item(id);
        }
        let encoded = value.strip_prefix("CLIPPI/1 capture-url ")?.strip_suffix('\n')?;
        if encoded.len() > 16_384 || encoded.len() % 4 == 1 {
            return None;
        }
        use base64::Engine;
        let url = String::from_utf8(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(encoded)
                .ok()?,
        )
        .ok()?;
        let parsed = url::Url::parse(&url).ok()?;
        (matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some())
            .then_some(Self::CaptureUrl(url))
    }
}

fn parse_item(value: &str) -> Option<Target> {
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse::<i64>().ok().filter(|id| *id > 0).map(Target::Item)
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Target>, String> {
    for arg in args {
        if let Some(encoded) = arg.strip_prefix("--open-file=") {
            use base64::Engine;
            let path = String::from_utf8(base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).map_err(|_| "无效文件路径编码".to_string())?)
                .map_err(|_| "无效文件路径编码".to_string())?;
            if !std::path::Path::new(&path).is_absolute() { return Err("文件路径必须是绝对路径".into()); }
            return Ok(Some(Target::OpenFile(path)));
        }
        if arg == "--restart" || arg.starts_with("--restart-parent-pid=") {
            continue;
        }
        match arg.as_str() {
            "--main" => return Ok(Some(Target::Main)),
            "--station" => return Ok(Some(Target::Station)),
            "--favorites" => return Ok(Some(Target::Favorites)),
            "--paste-plain" => return Ok(Some(Target::PastePlain)),
            "--continuous-paste" => return Ok(Some(Target::ContinuousPaste)),
            _ => {}
        }
        if let Some(id) = arg.strip_prefix("--item=") {
            return parse_item(id).map(Some).ok_or_else(|| "无效的快捷键条目 ID".into());
        }
        if let Some(encoded) = arg.strip_prefix("--capture-url-encoded=") {
            return Target::from_wire(&format!("CLIPPI/1 capture-url {encoded}\n"))
                .map(Some)
                .ok_or_else(|| "无效的网址编码或网址过长".into());
        }
        if let Some(url) = arg.strip_prefix("--capture-url=") {
            let parsed = url::Url::parse(url).map_err(|_| "无效的网址".to_string())?;
            if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
                return Err("只支持 HTTP 或 HTTPS 网页网址".into());
            }
            return Ok(Some(Target::CaptureUrl(url.to_string())));
        }
        return Err(format!("不支持的参数：{arg}"));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_url_argument_and_ipc_are_validated_and_round_trip() {
        for url in ["https://example.com/a path?q=1&x=中文", "https://example.com/?a=1", "https://example.com/?a=12", "https://example.com/?a=123"] {
            let target = Target::CaptureUrl(url.into());
            assert_eq!(Target::from_wire(&target.wire()), Some(target));
        }
        assert_eq!(
            parse(["--capture-url=https://example.com/".to_string()]).unwrap(),
            Some(Target::CaptureUrl("https://example.com/".into()))
        );
        assert!(parse(["--capture-url=file:///tmp/a".to_string()]).is_err());
        assert!(Target::from_wire("CLIPPI/1 capture-url !!!\n").is_none());
    }
}
