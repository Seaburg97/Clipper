#[cfg(target_os = "windows")]
static DRAG_WINDOW: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

pub fn dragging_from(hwnd: isize) -> bool {
    #[cfg(target_os = "windows")]
    { hwnd != 0 && DRAG_WINDOW.load(std::sync::atomic::Ordering::Acquire) == hwnd }
    #[cfg(not(target_os = "windows"))]
    { let _ = hwnd; false }
}

use std::path::Path;

pub fn open(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("原文件或目录已移动、删除，或暂不可用".into());
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        // Invoked on a dedicated thread by the view, including any shell
        // extensions that require an apartment-threaded COM context.
        let initialized = unsafe { windows::Win32::System::Ole::OleInitialize(None) }.is_ok();
        let path: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let result = unsafe {
            windows_sys::Win32::UI::Shell::ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                path.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if initialized {
            unsafe {
                windows::Win32::System::Ole::OleUninitialize();
            }
        }
        if result as isize <= 32 {
            return Err(format!("默认程序打开失败（{}）", result as isize));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let program = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::process::Command::new(program)
            .arg(path)
            .spawn()
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}

#[cfg(not(target_os = "windows"))]
pub fn queue_drag(
    _: isize,
    _: Vec<std::path::PathBuf>,
    _: bool,
) -> Result<async_channel::Receiver<Result<(), String>>, String> {
    Err("此构建仅在 Windows 支持向其他应用拖出文件".into())
}

#[cfg(target_os = "windows")]
mod drag_queue {
    use std::{
        collections::HashMap,
        path::PathBuf,
        sync::{Mutex, OnceLock, atomic::Ordering},
    };
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Input::KeyboardAndMouse::{GetAsyncKeyState, ReleaseCapture},
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{PostMessageW, WM_APP, WM_NCDESTROY},
        },
    };

    const MESSAGE: u32 = WM_APP + 0x4344;
    const SUBCLASS: usize = 0x434C4452;
    struct Request {
        paths: Vec<PathBuf>,
        text: bool,
        done: async_channel::Sender<Result<(), String>>,
    }
    fn requests() -> &'static Mutex<HashMap<isize, Request>> {
        static REQUESTS: OnceLock<Mutex<HashMap<isize, Request>>> = OnceLock::new();
        REQUESTS.get_or_init(Default::default)
    }

    pub fn queue(
        hwnd: isize,
        paths: Vec<PathBuf>,
        text: bool,
    ) -> Result<async_channel::Receiver<Result<(), String>>, String> {
        let (done, receiver) = async_channel::bounded(1);
        let mut pending = requests().lock().map_err(|_| "拖出队列不可用")?;
        if pending.contains_key(&hwnd) {
            return Err("正在拖出，请稍后重试".into());
        }
        unsafe {
            if hwnd == 0 || SetWindowSubclass(hwnd as HWND, Some(window_proc), SUBCLASS, 0) == 0 {
                return Err("无法初始化窗口拖出功能".into());
            }
            pending.insert(hwnd, Request { paths, text, done });
            super::DRAG_WINDOW.store(hwnd, Ordering::Release);
            if PostMessageW(hwnd as HWND, MESSAGE, 0, 0) == 0 {
                pending.remove(&hwnd);
                super::DRAG_WINDOW.store(0, Ordering::Release);
                return Err("无法启动文件拖出".into());
            }
        }
        Ok(receiver)
    }

    unsafe extern "system" fn window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        if message == MESSAGE {
            // Never hold the queue lock across the nested OLE message loop.
            let request = requests()
                .lock()
                .ok()
                .and_then(|mut queue| queue.remove(&(hwnd as isize)));
            if let Some(request) = request {
                let result = if GetAsyncKeyState(0x01) >= 0 {
                    Ok(()) // The user released before the posted request ran.
                } else {
                    ReleaseCapture();
                    crate::platform::station_drag::drag(&request.paths, request.text)
                };
                super::DRAG_WINDOW.store(0, Ordering::Release);
                let _ = request.done.try_send(result);
            }
            return 0;
        }
        if message == WM_NCDESTROY {
            let _ = super::DRAG_WINDOW.compare_exchange(hwnd as isize, 0, Ordering::AcqRel, Ordering::Acquire);
            if let Some(request) = requests()
                .lock()
                .ok()
                .and_then(|mut queue| queue.remove(&(hwnd as isize)))
            {
                let _ = request.done.try_send(Err("文件中转站窗口已关闭".into()));
            }
            RemoveWindowSubclass(hwnd, Some(window_proc), SUBCLASS);
        }
        DefSubclassProc(hwnd, message, wparam, lparam)
    }
}

#[cfg(target_os = "windows")]
pub use drag_queue::queue as queue_drag;
