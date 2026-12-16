//! A non-activating desktop drop target, with native dragging and fullscreen hiding.
use std::sync::Mutex;
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST},
    UI::{
        Input::KeyboardAndMouse::{GetCapture, GetDoubleClickTime, ReleaseCapture, SetCapture},
        Shell::{DefSubclassProc, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};
pub enum NativeEvent {
    Ball(crate::core::ball_policy::BallAction),
    DisplayMetricsChanged,
    ClearCopyQueue,
    ShelfGeometry {
        hwnd: isize,
        width: f32,
        height: f32,
        position: (i32, i32),
    },
    FavoritesResized { hwnd: isize, width: f32, height: f32 },
    StationClosed(isize),
    ForegroundChanged,
    MainGeometryChanged,
    PointerDown(i32, i32, bool),
    PointerReleased,
    BallGeometry { hwnd: isize, x: i32, y: i32, diameter: i32 },
}
const ID: usize = 0x434C4241;
static ACTIONS: std::sync::OnceLock<async_channel::Sender<NativeEvent>> =
    std::sync::OnceLock::new();
pub fn connect_actions() -> async_channel::Receiver<NativeEvent> {
    let (sender, receiver) = async_channel::unbounded();
    let _ = ACTIONS.set(sender);
    receiver
}
pub fn send_event(event: NativeEvent) {
    if let Some(sender) = ACTIONS.get() {
        let _ = sender.try_send(event);
    }
}
fn suppress_hidden_display_change(hwnd: HWND, message: u32) -> bool {
    if message != WM_DISPLAYCHANGE || unsafe { IsWindowVisible(hwnd) } != 0 {
        return false;
    }
    crate::services::poll_loop::wake_system();
    send_event(NativeEvent::DisplayMetricsChanged);
    true
}
fn dispatch_action(action: crate::core::ball_policy::BallAction) {
    send_event(NativeEvent::Ball(action));
}
static GESTURE: Mutex<crate::core::ball_policy::BallGesture> =
    Mutex::new(crate::core::ball_policy::BallGesture::new());
static POSITION: Mutex<Option<(i32, i32)>> = Mutex::new(None);
static RECORDING: Mutex<std::collections::VecDeque<(u8, i64)>> =
    Mutex::new(std::collections::VecDeque::new());
pub fn take_recording() -> Option<(u8, i64)> {
    RECORDING.lock().ok()?.pop_front()
}

pub fn take_position() -> Option<(i32, i32)> {
    POSITION.lock().ok()?.take()
}

pub fn configure(hwnd: isize, toast: bool) {
    unsafe {
        let hwnd = hwnd as HWND;
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE)
            | (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST) as i32;
        SetWindowLongW(hwnd, GWL_EXSTYLE, style);
        if toast {
            SetWindowSubclass(hwnd, Some(toast_proc), ID + 1, 0);
            let style = GetWindowLongW(hwnd, GWL_STYLE)
                & !((WS_BORDER | WS_DLGFRAME | WS_THICKFRAME | WS_CAPTION) as i32);
            SetWindowLongW(hwnd, GWL_STYLE, style);
            use windows_sys::Win32::Graphics::Dwm::*;
            let no_border = DWMWA_COLOR_NONE;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_BORDER_COLOR as u32,
                &no_border as *const _ as _,
                std::mem::size_of_val(&no_border) as u32,
            );
            let disabled = DWMNCRP_DISABLED;
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_NCRENDERING_POLICY as u32,
                &disabled as *const _ as _,
                std::mem::size_of_val(&disabled) as u32,
            );
        }
        if !toast {
            SetWindowSubclass(hwnd, Some(menu_proc), MENU_SUBCLASS, 1);
            SetWindowSubclass(hwnd, Some(ball_proc), ID, 0);
        }
    }
}

unsafe fn preserve_current_size(hwnd: HWND, suggested: LPARAM) {
    if suggested == 0 {
        return;
    }
    let suggested = unsafe { &mut *(suggested as *mut RECT) };
    let Some(current) = rect(hwnd as isize) else { return; };
    suggested.right = suggested
        .left
        .saturating_add(current.right.saturating_sub(current.left));
    suggested.bottom = suggested
        .top
        .saturating_add(current.bottom.saturating_sub(current.top));
}

pub fn place(hwnd: isize, x: i32, y: i32, width: i32, height: i32, visible: bool) {
    unsafe {
        SetWindowPos(
            hwnd as HWND,
            HWND_TOPMOST,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE
                | SWP_NOOWNERZORDER
                | SWP_FRAMECHANGED
                | if visible {
                    SWP_SHOWWINDOW
                } else {
                    SWP_HIDEWINDOW
                },
        );
    }
}

unsafe extern "system" fn toast_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if suppress_hidden_display_change(hwnd, message) {
        return 0;
    }
    match message {
        WM_NCCALCSIZE if w != 0 => 0,
        WM_NCHITTEST => DefSubclassProc(hwnd, message, w, l),
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        _ => DefSubclassProc(hwnd, message, w, l),
    }
}
pub fn hide(hwnd: isize) {
    unsafe {
        ShowWindowAsync(hwnd as HWND, SW_HIDE);
    }
}
pub fn repaint(hwnd: isize) {
    unsafe {
        windows_sys::Win32::Graphics::Gdi::InvalidateRect(hwnd as HWND, std::ptr::null(), 0);
    }
}
pub fn position_station(hwnd: isize, width: f32, height: f32, position: Option<(i32, i32)>) {
    place_station(hwnd, width, height, position, None);
}

fn place_station(
    hwnd: isize, width: f32, height: f32, position: Option<(i32, i32)>, centered: Option<bool>,
) {
    use crate::platform::monitor;
    unsafe {
        let scale = position.map_or_else(
            || (windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd as HWND) as f32 / 96.).max(1.),
            |(x, y)| monitor::get_scale_factor(x, y),
        );
        let (outer_width, outer_height, _, _) =
            crate::platform::quick_window::outer_size_for_client(
                hwnd as HWND,
                (width * scale).round() as i32,
                (height * scale).round() as i32,
            );
        if let Some(bounds) = rect(hwnd) {
            let (mut x, mut y) = position.unwrap_or((bounds.left, bounds.top));
            if let Some(centered) = centered {
                if let Some(area) = monitor::get_monitor_work_area(x, y) {
                    if centered {
                        x = area.x + (area.width - outer_width) / 2;
                        y = area.y + (area.height - outer_height) / 2;
                    }
                    (x, y) = crate::core::frontend::clamp_to_work_area(
                        x, y, outer_width, outer_height, &area,
                    );
                }
            }
            SetWindowPos(
                hwnd as HWND,
                HWND_TOPMOST,
                x,
                y,
                outer_width,
                outer_height,
                SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
            );
        }
    }
}

pub fn show_station(
    hwnd: isize, width: f32, height: f32, anchor: Option<(i32, i32)>, centered: bool,
) {
    place_station(hwnd, width, height, anchor, Some(centered));
    unsafe {
        let hwnd = hwnd as HWND;
        // Show without activating, then make a single foreground request.
        // SWP_SHOWWINDOW also avoids applying the launcher's startup show state.
        SetWindowPos(
            hwnd, HWND_TOPMOST, 0, 0, 0, 0,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        if GetForegroundWindow() != hwnd {
            activate_station(hwnd);
        }
    }
}

unsafe fn activate_station(hwnd: HWND) {
    use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};

    let foreground = GetForegroundWindow();
    let foreground_thread = GetWindowThreadProcessId(foreground, std::ptr::null_mut());
    let current_thread = GetCurrentThreadId();
    let attached = foreground_thread != 0
        && foreground_thread != current_thread
        && AttachThreadInput(current_thread, foreground_thread, 1) != 0;

    SetForegroundWindow(hwnd);
    if attached {
        AttachThreadInput(current_thread, foreground_thread, 0);
    }
    log::info!("file station foreground acquired={}", GetForegroundWindow() == hwnd);
}

const MENU_MESSAGE: u32 = WM_APP + 0x434D;
const MENU_SUBCLASS: usize = 0x434C4D45;
static MENU_GATE: crate::core::ball_policy::PopupMenuGate =
    crate::core::ball_policy::PopupMenuGate::new();
pub fn install_context_menu(hwnd: isize) {
    unsafe {
        SetWindowSubclass(hwnd as HWND, Some(menu_proc), MENU_SUBCLASS, 0);
    }
}
pub fn configure_main(hwnd: isize) {
    unsafe {
        SetWindowSubclass(hwnd as HWND, Some(main_geometry_proc), ID + 5, 0);
    }
}
unsafe extern "system" fn main_geometry_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == crate::platform::launch::SHOW_WINDOW_MESSAGE {
        crate::platform::launch::request_window(w);
        return 0;
    }
    if suppress_hidden_display_change(hwnd, message) {
        return 0;
    }
    if message == WM_DPICHANGED {
        unsafe { preserve_current_size(hwnd, l) };
    }
    let result = DefSubclassProc(hwnd, message, w, l);
    if matches!(message, WM_DISPLAYCHANGE | WM_SETTINGCHANGE | WM_THEMECHANGED | WM_SHOWWINDOW) {
        crate::services::poll_loop::wake_system();
    }
    if matches!(message, WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE) {
        send_event(NativeEvent::DisplayMetricsChanged);
    }
    if matches!(message, WM_EXITSIZEMOVE | WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE) {
        send_event(NativeEvent::MainGeometryChanged);
    }
    result
}
pub fn configure_station(hwnd: isize) {
    unsafe {
        let hwnd = hwnd as HWND;
        SetWindowSubclass(hwnd, Some(station_proc), ID + 4, 0);
        let style = (GetWindowLongW(hwnd, GWL_EXSTYLE) | WS_EX_TOOLWINDOW as i32)
            & !(WS_EX_APPWINDOW as i32);
        SetWindowLongW(hwnd, GWL_EXSTYLE, style);
    }
}
unsafe extern "system" fn station_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if suppress_hidden_display_change(hwnd, message) {
        return 0;
    }
    if message == WM_EXITSIZEMOVE {
        if let (Some(bounds), Some((width, height))) = (
            rect(hwnd as isize),
            crate::platform::quick_window::client_size(hwnd as isize),
        ) {
            send_event(NativeEvent::ShelfGeometry {
                hwnd: hwnd as isize,
                width,
                height,
                position: (bounds.left, bounds.top),
            });
        }
    }
    if matches!(message, WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE) {
        send_event(NativeEvent::MainGeometryChanged);
        send_event(NativeEvent::DisplayMetricsChanged);
    }
    if message == WM_DESTROY {
        send_event(NativeEvent::StationClosed(hwnd as isize));
    }
    if message == WM_ACTIVATE && (w & 0xffff) == WA_INACTIVE as usize
        && !crate::platform::file_shelf::dragging_from(hwnd as isize) {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    }
    DefSubclassProc(hwnd, message, w, l)
}
pub fn station_pointer_down(hwnd: isize, x: i32, y: i32) {
    if crate::platform::file_shelf::dragging_from(hwnd) { return; }
    unsafe {
        if IsWindowVisible(hwnd as HWND) == 0 { return; }
        if let Some(bounds) = rect(hwnd) {
            if x < bounds.left || x >= bounds.right || y < bounds.top || y >= bounds.bottom {
                PostMessageW(hwnd as HWND, WM_CLOSE, 0, 0);
            }
        }
    }
}

pub fn configure_queue(hwnd: isize) {
    configure(hwnd, true);
    unsafe {
        let hwnd = hwnd as HWND;
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) & !(WS_EX_TRANSPARENT as i32);
        SetWindowLongW(hwnd, GWL_EXSTYLE, style);
        SetWindowSubclass(hwnd, Some(queue_proc), ID + 2, 0);
    }
}
unsafe extern "system" fn queue_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if message == WM_NCHITTEST {
        return HTCLIENT as LRESULT;
    }
    DefSubclassProc(hwnd, message, w, l)
}
unsafe extern "system" fn menu_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    show_help: usize,
) -> LRESULT {
    match message {
        WM_RBUTTONUP | WM_CONTEXTMENU => {
            if MENU_GATE.try_queue() && PostMessageW(hwnd, MENU_MESSAGE, 0, 0) == 0 {
                MENU_GATE.finish();
            }
            0
        }
        MENU_MESSAGE => {
            crate::platform::tray::show_shared_menu(hwnd as isize, show_help != 0);
            MENU_GATE.finish();
            0
        }
        _ => DefSubclassProc(hwnd, message, w, l),
    }
}
pub fn rect(hwnd: isize) -> Option<RECT> {
    let mut rect: RECT = unsafe { std::mem::zeroed() };
    (unsafe { GetWindowRect(hwnd as HWND, &mut rect) } != 0).then_some(rect)
}

pub fn foreground_fullscreen() -> bool {
    unsafe {
        let foreground = GetForegroundWindow();
        let owner = GetAncestor(foreground, GA_ROOTOWNER);
        let hwnd = if owner.is_null() { foreground } else { owner };
        if hwnd.is_null() || IsIconic(hwnd) != 0 {
            return false;
        }
        let mut class = [0u16; 128];
        let len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
        if matches!(
            String::from_utf16_lossy(&class[..len.max(0) as usize]).as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd"
        ) {
            return false;
        }
        let mut window: RECT = std::mem::zeroed();
        let mut monitor: MONITORINFO = std::mem::zeroed();
        monitor.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
        if GetWindowRect(hwnd, &mut window) == 0
            || GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            ) == 0
        {
            return false;
        }
        covers_monitor(window, monitor.rcMonitor)
    }
}

fn covers_monitor(window: RECT, monitor: RECT) -> bool {
    crate::core::ball_policy::covers_monitor(
        (window.left, window.top, window.right, window.bottom),
        (monitor.left, monitor.top, monitor.right, monitor.bottom),
    )
}

const LONG_PRESS_TIMER: usize = 0x434C400;
unsafe extern "system" fn long_press_timer(hwnd: HWND, _: u32, _: usize, _: u32) {
    KillTimer(hwnd, LONG_PRESS_TIMER);
    let now = std::time::Instant::now();
    let (action, remaining) = GESTURE.lock().ok().map(|mut gesture| {
        let action = gesture.held(now);
        (action, gesture.hold_remaining(now))
    }).unwrap_or((None, None));
    if let Some(action) = action {
        // Release capture before activating the station, not on mouse-up.
        if GetCapture() == hwnd { ReleaseCapture(); }
        dispatch_action(action);
    } else if let Some(remaining) = remaining {
        let milliseconds = remaining.as_nanos().div_ceil(1_000_000).clamp(1, u32::MAX as u128) as u32;
        SetTimer(hwnd, LONG_PRESS_TIMER, milliseconds, Some(long_press_timer));
    }
}

unsafe extern "system" fn ball_proc(
    hwnd: HWND,
    message: u32,
    w: WPARAM,
    l: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if suppress_hidden_display_change(hwnd, message) {
        return 0;
    }
    unsafe {
        let dpi_size = if message == WM_DPICHANGED {
            rect(hwnd as isize).map(|bounds| {
                (bounds.right - bounds.left, bounds.bottom - bounds.top)
            })
        } else {
            None
        };
        if message == WM_DPICHANGED {
            preserve_current_size(hwnd, l);
        }
        match message {
            WM_MOUSEWHEEL => {
                let delta = (w >> 16) as u16 as i16;
                if delta != 0 {
                    let was_recording =
                        crate::platform::clipboard::set_continuous_capture(delta > 0);
                    if was_recording != (delta > 0) {
                        if let Ok(mut recording) = RECORDING.lock() {
                            crate::services::poll_loop::wake();
                            recording.push_back((
                                if delta > 0 { 1 } else { 2 },
                                chrono::Utc::now().timestamp_micros(),
                            ));
                        }
                    }
                    if delta < 0 {
                        send_event(NativeEvent::ClearCopyQueue);
                    }
                }
                0
            }
            WM_NCCALCSIZE if w != 0 => 0,
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                let mut point: POINT = std::mem::zeroed();
                GetCursorPos(&mut point);
                let action = GESTURE.lock().ok().and_then(|mut gesture| {
                    gesture.down(
                        (point.x, point.y),
                        std::time::Instant::now(),
                        std::time::Duration::from_millis(GetDoubleClickTime() as u64),
                    )
                });
                SetCapture(hwnd);
                if let Some(action) = action {
                    dispatch_action(action);
                } else {
                    SetTimer(hwnd, LONG_PRESS_TIMER, crate::core::ball_policy::BallGesture::HOLD.as_millis() as u32, Some(long_press_timer));
                }
                0
            }
            WM_EXITSIZEMOVE | WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
                if let Some(bounds) = rect(hwnd as isize) {
                    send_event(NativeEvent::BallGeometry {
                        hwnd: hwnd as isize,
                        x: bounds.left,
                        y: bounds.top,
                        diameter: bounds.right - bounds.left,
                    });
                }
                if matches!(message, WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE) {
                    send_event(NativeEvent::DisplayMetricsChanged);
                }
                let result = DefSubclassProc(hwnd, message, w, l);
                if let (Some((width, height)), Some(bounds)) =
                    (dpi_size, rect(hwnd as isize))
                {
                    SetWindowPos(
                        hwnd,
                        std::ptr::null_mut(),
                        bounds.left,
                        bounds.top,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
                    );
                }
                result
            }
            WM_LBUTTONUP => {
                KillTimer(hwnd, LONG_PRESS_TIMER);
                let mut point: POINT = std::mem::zeroed();
                GetCursorPos(&mut point);
                let action = GESTURE.lock().ok().and_then(|mut gesture| {
                    gesture.up((point.x, point.y), std::time::Instant::now())
                });
                if GetCapture() == hwnd {
                    ReleaseCapture();
                }
                if let Some(action) = action {
                    dispatch_action(action);
                }
                0
            }
            WM_MOUSEMOVE if GetCapture() == hwnd => {
                let mut point: POINT = std::mem::zeroed();
                GetCursorPos(&mut point);
                let dragging = GESTURE
                    .lock()
                    .ok()
                    .is_some_and(|mut gesture| gesture.moved((point.x, point.y)));
                if dragging {
                    KillTimer(hwnd, LONG_PRESS_TIMER);
                    ReleaseCapture();
                    let position =
                        ((point.y as u16 as u32) << 16 | point.x as u16 as u32) as LPARAM;
                    DefWindowProcW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, position);
                    if let Some(bounds) = rect(hwnd as isize) {
                        if let Ok(mut last) = POSITION.lock() {
                            *last = Some((bounds.left, bounds.top));
                            crate::services::poll_loop::wake();
                        }
                    }
                }
                0
            }
            WM_CANCELMODE | WM_CAPTURECHANGED => {
                KillTimer(hwnd, LONG_PRESS_TIMER);
                if let Ok(mut gesture) = GESTURE.lock() {
                    gesture.capture_lost();
                }
                DefSubclassProc(hwnd, message, w, l)
            }
            WM_NCHITTEST => {
                if let Some(bounds) = rect(hwnd as isize) {
                    let x = (l as u32 & 0xffff) as i16 as f64;
                    let y = ((l as u32 >> 16) & 0xffff) as i16 as f64;
                    let rx = (bounds.right - bounds.left) as f64 / 2.;
                    let ry = (bounds.bottom - bounds.top) as f64 / 2.;
                    let dx = (x - bounds.left as f64 - rx) / rx.max(1.);
                    let dy = (y - bounds.top as f64 - ry) / ry.max(1.);
                    if dx * dx + dy * dy > 1. {
                        return HTTRANSPARENT as LRESULT;
                    }
                }
                HTCLIENT as LRESULT
            }
            _ => DefSubclassProc(hwnd, message, w, l),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn queued_outgoing_drag_prevents_blur_close_and_releases_guard_on_destroy() {
        unsafe {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let hwnd = CreateWindowExW(0, class.as_ptr(), std::ptr::null(), WS_POPUP,
                -32000, -32000, 20, 20, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null());
            assert!(!hwnd.is_null());
            configure_station(hwnd as isize);
            let receiver = crate::platform::file_shelf::queue_drag(hwnd as isize, vec![std::path::PathBuf::from(r"C:\test.txt")], false).unwrap();
            assert!(crate::platform::file_shelf::dragging_from(hwnd as isize));
            SendMessageW(hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0);
            let mut message: MSG = std::mem::zeroed();
            assert_eq!(PeekMessageW(&mut message, hwnd, WM_CLOSE, WM_CLOSE, PM_REMOVE), 0);
            assert_ne!(IsWindow(hwnd), 0);
            DestroyWindow(hwnd);
            assert!(!crate::platform::file_shelf::dragging_from(hwnd as isize));
            assert!(receiver.try_recv().unwrap().is_err());
        }
    }

    #[test]
    fn manual_close_and_focus_loss_publish_station_cleanup() {
        let events = connect_actions();
        let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
        for focus_loss in [false, true] {
            unsafe {
                let hwnd = CreateWindowExW(0, class.as_ptr(), std::ptr::null(), WS_POPUP,
                    -32000, -32000, 20, 20, std::ptr::null_mut(), std::ptr::null_mut(),
                    std::ptr::null_mut(), std::ptr::null());
                assert!(!hwnd.is_null());
                configure_station(hwnd as isize);
                if focus_loss {
                    SendMessageW(hwnd, WM_ACTIVATE, WA_INACTIVE as usize, 0);
                    let mut message: MSG = std::mem::zeroed();
                    assert_ne!(PeekMessageW(&mut message, hwnd, WM_CLOSE, WM_CLOSE, PM_REMOVE), 0);
                    DispatchMessageW(&message);
                } else {
                    SendMessageW(hwnd, WM_CLOSE, 0, 0);
                }
                assert_eq!(IsWindow(hwnd), 0);
                let mut closed = false;
                while let Ok(event) = events.try_recv() {
                    closed |= matches!(event, NativeEvent::StationClosed(closed) if closed == hwnd as isize);
                }
                assert!(closed, "destroyed station did not notify resource cleanup");
            }
        }
    }

    #[test]
    fn fullscreen_requires_covering_monitor_not_just_work_area() {
        let monitor = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert!(covers_monitor(monitor, monitor));
        assert!(!covers_monitor(
            RECT {
                bottom: 1040,
                ..monitor
            },
            monitor
        ));
        assert!(!covers_monitor(
            RECT {
                right: -100,
                ..monitor
            },
            monitor
        ));
    }
}
