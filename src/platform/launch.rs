//! Single-instance IPC. Only predefined window-opening actions are accepted.
use crate::core::launch::Target;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::OnceLock,
    time::Duration,
};

const ADDRESS: &str = "127.0.0.1:19876";
const ACK: &str = "CLIPPI/1 OK\n";
const LEGACY_RESTART_WAIT_ATTEMPTS: usize = 40;
const RESTART_WAIT_INTERVAL: Duration = Duration::from_millis(50);
fn requests() -> &'static (async_channel::Sender<Target>, async_channel::Receiver<Target>) {
    static REQUESTS: OnceLock<(async_channel::Sender<Target>, async_channel::Receiver<Target>)> =
        OnceLock::new();
    REQUESTS.get_or_init(async_channel::unbounded)
}

#[cfg(target_os = "windows")]
pub const SHOW_WINDOW_MESSAGE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x434C;

#[cfg(target_os = "windows")]
pub fn request_window(parameter: usize) {
    match parameter {
        1 => request(Target::Main),
        2 => request(Target::Station),
        3 => request(Target::Favorites),
        4 => request(Target::PastePlain),
        5 => request(Target::ContinuousPaste),
        _ => {}
    }
}

#[cfg(target_os = "windows")]
pub fn request_browser_url(action_id: &str) -> Result<(), String> {
    let action_id = uuid::Uuid::parse_str(action_id.trim())
        .map_err(|_| crate::core::i18n_keys::I18nKey::InvalidFavoritesQuickerActionId.text().to_owned())?;
    launch_quicker_uri(format!("quicker:runaction:{action_id}?capture-url"))
}

#[cfg(target_os = "windows")]
pub fn request_open_file(action_id: &str, path: &str) -> Result<(), String> {
    let action_id = uuid::Uuid::parse_str(action_id.trim())
        .map_err(|_| crate::core::i18n_keys::I18nKey::InvalidFavoritesQuickerActionId.text().to_owned())?;
    use base64::Engine;
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(path.as_bytes());
    let uri = format!("quicker:runaction:{action_id}?--open-file={encoded}");
    let uri: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(std::ptr::null_mut(), std::ptr::null(), uri.as_ptr(), std::ptr::null(), std::ptr::null(), windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL)
    };
    if result as isize <= 32 { return Err("无法启动 Quicker，请确认已安装 Quicker".into()); }
    Ok(())
}

#[cfg(target_os = "windows")]
fn launch_quicker_uri(uri: String) -> Result<(), String> {
    let uri: Vec<u16> = uri.encode_utf16().chain(std::iter::once(0)).collect();
    let result = unsafe {
        windows_sys::Win32::UI::Shell::ShellExecuteW(
            std::ptr::null_mut(), std::ptr::null(), uri.as_ptr(), std::ptr::null(), std::ptr::null(),
            windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL,
        )
    };
    if result as isize <= 32 { return Err("无法启动 Quicker，请确认已安装 Quicker".into()); }
    Ok(())
}

pub fn request(target: Target) {
    let _ = requests().0.try_send(target);
}

pub fn request_receiver() -> async_channel::Receiver<Target> {
    requests().1.clone()
}

#[cfg(target_os = "windows")]
fn wait_for_restart_parent() -> Result<bool, String> {
    use windows_sys::Win32::{
        Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0},
        System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE},
    };

    let parent_pid = std::env::args()
        .find_map(|arg| arg.strip_prefix("--restart-parent-pid=")?.parse::<u32>().ok());
    let Some(parent_pid) = parent_pid.filter(|pid| *pid != std::process::id()) else {
        return Ok(false);
    };
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, parent_pid) };
    if process.is_null() {
        let error = unsafe { GetLastError() };
        if error == ERROR_INVALID_PARAMETER {
            return Ok(true);
        }
        return Err(format!(
            "无法等待旧实例退出（PID {parent_pid}）：{}",
            std::io::Error::from_raw_os_error(error as i32)
        ));
    }
    let result = unsafe { WaitForSingleObject(process, u32::MAX) };
    unsafe { CloseHandle(process) };
    if result == WAIT_OBJECT_0 {
        Ok(true)
    } else {
        Err(format!("等待旧实例退出失败（PID {parent_pid}，状态 {result}）"))
    }
}

fn receive(mut stream: TcpStream) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(500)))?;
    stream.set_write_timeout(Some(Duration::from_millis(500)))?;
    writeln!(stream, "CLIPPI/1 PID {}", std::process::id())?;
    let mut line = String::new();
    BufReader::new((&mut stream).take(32 * 1024)).read_line(&mut line)?;
    if let Some(target) = Target::from_wire(&line) {
        request(target);
        stream.write_all(ACK.as_bytes())?;
    }
    Ok(())
}

fn forward(address: SocketAddr, target: Target) -> Result<(), String> {
    let timeout = Duration::from_millis(800);
    let mut stream = TcpStream::connect_timeout(&address, timeout).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    let mut greeting = String::new();
    BufReader::new((&mut stream).take(64))
        .read_line(&mut greeting)
        .map_err(|_| "已有进程未响应；若运行的是旧版，请先从托盘退出再重新打开".to_string())?;
    let owner = greeting
        .strip_prefix("CLIPPI/1 PID ")
        .and_then(|pid| pid.trim().parse::<u32>().ok())
        .filter(|pid| *pid != 0)
        .ok_or("已有进程不支持窗口调用参数，请退出旧版后重试")?;
    // Quicker grants the launched client foreground rights. Pass those rights
    // to the existing owner before it handles the window-opening request.
    #[cfg(all(target_os = "windows", not(test)))]
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow(owner);
    }
    #[cfg(any(not(target_os = "windows"), test))]
    let _ = owner;
    let wire = target.wire();
    stream
        .write_all(wire.as_bytes())
        .map_err(|e| e.to_string())?;
    let mut reply = String::new();
    BufReader::new(stream.take(64))
        .read_line(&mut reply)
        .map_err(|_| "已有进程未响应；若运行的是旧版，请先从托盘退出再重新打开".to_string())?;
    if reply != ACK {
        return Err("已有进程不支持窗口调用参数，请退出旧版后重试".into());
    }
    Ok(())
}

/// True owns the application; false forwarded the request to the existing owner.
pub fn start_or_forward(target: Option<Target>, restart: bool) -> Result<bool, String> {
    #[cfg(target_os = "windows")]
    let parent_exited = restart && wait_for_restart_parent()?;
    #[cfg(not(target_os = "windows"))]
    let parent_exited = false;
    if parent_exited {
        log::info!("restart parent exited; acquiring the single-instance listener");
    }
    let mut attempts = if restart && !parent_exited {
        LEGACY_RESTART_WAIT_ATTEMPTS
    } else {
        1
    };
    loop {
        match TcpListener::bind(ADDRESS) {
            Ok(listener) => {
                std::thread::Builder::new()
                    .name("window-launch-ipc".into())
                    .spawn(move || {
                        for stream in listener.incoming().flatten() {
                            let _ = receive(stream);
                        }
                    })
                    .map_err(|e| e.to_string())?;
                if let Some(target) = target {
                    request(target);
                }
                return Ok(true);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
                attempts -= 1;
                if restart && attempts > 0 {
                    std::thread::sleep(RESTART_WAIT_INTERVAL);
                    continue;
                }
                if restart {
                    return Err("旧进程尚未退出，未启动重复实例，请稍后重试".into());
                }
                forward(ADDRESS.parse().unwrap(), target.unwrap_or(Target::Resume))?;
                return Ok(false);
            }
            Err(error) => return Err(format!("无法启动本地窗口调用服务：{error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn existing_instance_receives_window_request_and_acknowledges() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let thread = std::thread::spawn(move || receive(listener.accept().unwrap().0).unwrap());
        forward(address, Target::Resume).unwrap();
        thread.join().unwrap();
        let receiver = request_receiver();
        assert_eq!(receiver.try_recv().ok(), Some(Target::Resume));
        assert!(receiver.try_recv().is_err());
    }
}
