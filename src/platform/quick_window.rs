//! Native input policy and frame for the Windows quick popup.
//!
//! The popup is a display surface, never a keyboard-focus owner. Search input
//! comes exclusively from `keyboard_hook`; no input queues are joined and no
//! focus is acquired, reasserted, or restored by this module.
//!
//! The popup also owns its native frame here: the client has to cover the whole
//! window so the painted rows reach every edge, and DWM has to draw the rounded
//! corners and the 1px stroke. GPUI's own `WM_NCCALCSIZE` handler insets the
//! client by the frame thickness on the left, right and bottom (the top gets
//! none), which showed up as three unpainted strips inside the popup.

use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
    Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_DEFAULT,
        DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    },
    UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
    UI::WindowsAndMessaging::{
        GetClientRect, GetWindowLongW, GetWindowRect, SetWindowLongW, SetWindowPos, GWL_EXSTYLE,
        GWL_STYLE, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCLIENT, HTLEFT, HTRIGHT, HTTOP,
        HTTOPLEFT, HTTOPRIGHT, HWND_TOPMOST, MA_NOACTIVATE, MINMAXINFO, PA_NOACTIVATE,
        SWP_FRAMECHANGED, SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
        SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_EXITSIZEMOVE,
        WM_GETMINMAXINFO, WM_MOUSEACTIVATE, WM_NCCALCSIZE, WM_NCDESTROY, WM_NCHITTEST,
        WM_POINTERACTIVATE, WM_SETTINGCHANGE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_THICKFRAME,
    },
};

const SUBCLASS_ID: usize = 0x434C_5050;
pub fn client_size(hwnd: isize) -> Option<(f32, f32)> {
    unsafe {
        let mut rect: RECT = std::mem::zeroed();
        if GetClientRect(hwnd as HWND, &mut rect) == 0
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            return None;
        }
        let scale =
            (windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd as HWND) as f32 / 96.).max(1.);
        Some((
            (rect.right - rect.left) as f32 / scale,
            (rect.bottom - rect.top) as f32 / scale,
        ))
    }
}

fn resize_hit_test(x: i32, y: i32, width: i32, height: i32, border: i32) -> i32 {
    (match (
        x < border,
        x >= width - border,
        y < border,
        y >= height - border,
    ) {
        (true, _, true, _) => HTTOPLEFT,
        (_, true, true, _) => HTTOPRIGHT,
        (true, _, _, true) => HTBOTTOMLEFT,
        (_, true, _, true) => HTBOTTOMRIGHT,
        (true, _, _, _) => HTLEFT,
        (_, true, _, _) => HTRIGHT,
        (_, _, true, _) => HTTOP,
        (_, _, _, true) => HTBOTTOM,
        _ => HTCLIENT,
    }) as i32
}

/// Install the mandatory non-activating policy before the popup can be shown.
/// Failure leaves the caller responsible for keeping the popup hidden.
pub fn install(hwnd: isize) -> Result<(), &'static str> {
    let hwnd = hwnd as HWND;
    if hwnd.is_null() {
        return Err("missing quick window handle");
    }
    // SAFETY: the caller supplies its own GPUI window on the owning UI thread.
    // The subclass only makes activation decisions and forwards other messages.
    unsafe {
        if SetWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID, 0) == 0 {
            return Err("could not install quick window input policy");
        }
        // Let DWM draw the popup frame: rounded corners plus the system 1px
        // stroke. The popup paints square, so the corners are the system's and
        // stay antialiased by DWM instead of the app's transparent surface.
        let size = std::mem::size_of::<u32>() as u32;
        let rounded = DWMWCP_ROUND as u32;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            &rounded as *const _ as _,
            size,
        );
        let border = DWMWA_COLOR_DEFAULT;
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            &border as *const _ as _,
            size,
        );
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE)
            | (WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST) as i32;
        SetWindowLongW(hwnd, GWL_EXSTYLE, style);
        if GetWindowLongW(hwnd, GWL_EXSTYLE) & WS_EX_NOACTIVATE as i32 == 0 {
            return Err("could not apply WS_EX_NOACTIVATE");
        }
        // DWM only gives a top-level window its drop shadow when the window has
        // a sizing frame. Keep its client covering the frame, and expose the
        // native sizing edges while preserving the non-activating input policy.
        let window_style = GetWindowLongW(hwnd, GWL_STYLE);
        SetWindowLongW(hwnd, GWL_STYLE, window_style | WS_THICKFRAME as i32);
        if SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_FRAMECHANGED
                | SWP_HIDEWINDOW
                | SWP_NOACTIVATE
                | SWP_NOMOVE
                | SWP_NOSIZE
                | SWP_NOZORDER,
        ) == 0
        {
            return Err("could not initialize non-activating quick window");
        }
    }
    Ok(())
}

pub fn outer_size_for_client(
    hwnd: *mut std::ffi::c_void,
    client_width: i32,
    client_height: i32,
) -> (i32, i32, i32, i32) {
    // ^ (outer_width, outer_height, client_left_offset, client_top_offset)
    use windows_sys::Win32::Foundation::{GetLastError, POINT, RECT};
    use windows_sys::Win32::Graphics::Gdi::ClientToScreen;
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowRect};

    let mut window_rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    let mut client_rect = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: `hwnd` is the quick window owned by this process and both APIs
    // only write to the provided stack-allocated RECT values.
    let measured = unsafe {
        GetWindowRect(hwnd, &mut window_rect) != 0 && GetClientRect(hwnd, &mut client_rect) != 0
    };
    if !measured {
        log::warn!(
            "quick window frame measurement failed: win32 error {}",
            unsafe { GetLastError() }
        );
        return (client_width, client_height, 0, 0);
    }

    let frame_width =
        ((window_rect.right - window_rect.left) - (client_rect.right - client_rect.left)).max(0);
    let frame_height =
        ((window_rect.bottom - window_rect.top) - (client_rect.bottom - client_rect.top)).max(0);

    // Measure where the client origin sits on screen relative to the window
    // origin.  On the first call (window still hidden) the offset is typically
    // (0,0); after `WM_NCCALCSIZE` has run it reflects the actual insets.
    // SAFETY: `hwnd` is our window; `ClientToScreen` writes to stack POINT.
    let mut client_origin = POINT { x: 0, y: 0 };
    let left_offset = unsafe { ClientToScreen(hwnd, &mut client_origin) }
        .checked_sub(1) // 0 means failure
        .map(|_| (client_origin.x - window_rect.left).max(0))
        .unwrap_or(0);
    let top_offset = (client_origin.y - window_rect.top).max(0);

    (
        client_width + frame_width,
        client_height + frame_height,
        left_offset,
        top_offset,
    )
}

/// The only show primitive for the quick popup. Callers cannot opt into activation.
pub fn show_at(hwnd: isize, x: i32, y: i32, width: i32, height: i32) -> bool {
    // SAFETY: the caller supplies the installed popup's HWND on the UI thread.
    unsafe {
        SetWindowPos(
            hwnd as HWND,
            HWND_TOPMOST,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
        ) != 0
    }
}

/// Hide without transferring activation to any owner window.
pub fn hide(hwnd: isize) -> bool {
    // SAFETY: the caller supplies the installed popup's HWND on the UI thread.
    unsafe {
        SetWindowPos(
            hwnd as HWND,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_HIDEWINDOW
                | SWP_NOACTIVATE
                | SWP_NOOWNERZORDER
                | SWP_NOMOVE
                | SWP_NOSIZE
                | SWP_NOZORDER,
        ) != 0
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    match message {
        // The painted popup has to reach every edge: returning 0 makes the
        // client cover the whole window instead of GPUI's left/right/bottom
        // frame insets, and the DWM frame clips the square corners.
        WM_NCCALCSIZE if wparam != 0 => 0,
        WM_NCHITTEST => unsafe {
            let mut rect: RECT = std::mem::zeroed();
            if GetWindowRect(hwnd, &mut rect) == 0 {
                return HTCLIENT as LRESULT;
            }
            let x = (lparam as u32 & 0xffff) as i16 as i32 - rect.left;
            let y = ((lparam as u32 >> 16) & 0xffff) as i16 as i32 - rect.top;
            let scale = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32 / 96.0;
            let hit = resize_hit_test(
                x,
                y,
                rect.right - rect.left,
                rect.bottom - rect.top,
                (6.0 * scale.max(1.0)).round() as i32,
            );
            if hit == HTCLIENT as i32 {
                // Let GPUI inspect its WindowControlArea::Drag hitbox in the
                // title area. Native resize edges remain handled above it.
                DefSubclassProc(hwnd, message, wparam, lparam)
            } else {
                hit as LRESULT
            }
        },
        WM_GETMINMAXINFO => unsafe {
            let result = DefSubclassProc(hwnd, message, wparam, lparam);
            let info = &mut *(lparam as *mut MINMAXINFO);
            let scale =
                (windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd) as f32 / 96.0).max(1.0);
            info.ptMinTrackSize.x = (crate::core::settings::FAVORITES_MIN_WIDTH * scale) as i32;
            info.ptMinTrackSize.y = (crate::core::settings::FAVORITES_MIN_HEIGHT * scale) as i32;
            result
        },
        WM_EXITSIZEMOVE => unsafe {
            if let Some(size) = client_size(hwnd as isize) {
                crate::platform::station_ball::send_event(
                    crate::platform::station_ball::NativeEvent::FavoritesResized {
                        hwnd: hwnd as isize,
                        width: size.0,
                        height: size.1,
                    },
                );
            }
            DefSubclassProc(hwnd, message, wparam, lparam)
        },
        // Handle both ordinary clicks/active-window tracking and touch/pen.
        // Preserve the input message so buttons and search still receive clicks.
        WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
        WM_POINTERACTIVATE => PA_NOACTIVATE as LRESULT,
        // GPUI 0.2.2 restores disconnected-monitor windows with activating
        // ShowWindow(SW_SHOWNORMAL). The WindowManager topology poll already
        // handles migration with show_at, so that fallback must never run here.
        WM_DPICHANGED => {
            crate::platform::station_ball::send_event(
                crate::platform::station_ball::NativeEvent::DisplayMetricsChanged,
            );
            DefSubclassProc(hwnd, message, wparam, lparam)
        },
        WM_DISPLAYCHANGE => {
            crate::services::poll_loop::wake_system();
            crate::platform::station_ball::send_event(
                crate::platform::station_ball::NativeEvent::DisplayMetricsChanged,
            );
            0
        },
        WM_SETTINGCHANGE => {
            crate::platform::station_ball::send_event(
                crate::platform::station_ball::NativeEvent::DisplayMetricsChanged,
            );
            DefSubclassProc(hwnd, message, wparam, lparam)
        },
        WM_NCDESTROY => {
            // SAFETY: remove only our subclass and forward final destruction.
            unsafe {
                RemoveWindowSubclass(hwnd, Some(window_proc), SUBCLASS_ID);
                DefSubclassProc(hwnd, message, wparam, lparam)
            }
        }
        // SAFETY: all remaining native behavior belongs to GPUI/Windows.
        _ => unsafe { DefSubclassProc(hwnd, message, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::GetFocus;
    use windows_sys::Win32::UI::Shell::GetWindowSubclass;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GetForegroundWindow, GetGUIThreadInfo,
        GetWindowThreadProcessId, IsWindowVisible, SendMessageW, GUITHREADINFO, WS_POPUP,
    };

    struct TestWindow(HWND);

    impl TestWindow {
        fn new(owner: HWND) -> Self {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            // SAFETY: built-in window class, no pointer parameters or callbacks.
            // Off-screen and initially hidden: this never opens an application.
            let hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class.as_ptr(),
                    std::ptr::null(),
                    WS_POPUP,
                    -32000,
                    -32000,
                    1,
                    1,
                    owner,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                )
            };
            assert!(!hwnd.is_null(), "create native test window");
            Self(hwnd)
        }
    }

    impl Drop for TestWindow {
        fn drop(&mut self) {
            // SAFETY: created on this test thread and destroyed exactly once.
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }

    fn input_snapshot() -> (HWND, HWND, HWND) {
        // SAFETY: read-only queries; initialized GUITHREADINFO with required size.
        unsafe {
            let foreground = GetForegroundWindow();
            let thread = GetWindowThreadProcessId(foreground, std::ptr::null_mut());
            let mut info: GUITHREADINFO = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
            assert_ne!(GetGUIThreadInfo(thread, &mut info), 0);
            (foreground, info.hwndFocus, GetFocus())
        }
    }

    #[test]
    fn repeated_show_hide_and_pointer_activation_preserve_input_owner() {
        let owner = TestWindow::new(std::ptr::null_mut());
        let popup = TestWindow::new(owner.0);
        install(popup.0 as isize).expect("install non-activating policy");
        let before = input_snapshot();
        let mut data = 0;
        assert_ne!(
            unsafe { GetWindowSubclass(popup.0, Some(window_proc), SUBCLASS_ID, &mut data) },
            0
        );

        for _ in 0..100 {
            assert!(show_at(popup.0 as isize, -32000, -32000, 1, 1));
            assert_eq!(input_snapshot(), before, "show changed input ownership");
            // SAFETY: send activation queries to our own live window on its thread.
            unsafe {
                assert_ne!(IsWindowVisible(popup.0), 0);
                assert_ne!(
                    GetWindowSubclass(popup.0, Some(window_proc), SUBCLASS_ID, &mut data),
                    0,
                    "native subclass lost after show"
                );
                assert_eq!(
                    SendMessageW(popup.0, WM_MOUSEACTIVATE, owner.0 as usize, 0),
                    MA_NOACTIVATE as isize
                );
                assert_eq!(
                    // User32 discards synthetic pointer messages without a live
                    // pointer ID; exercise the installed callback without injecting
                    // touch input into the user's desktop.
                    window_proc(
                        popup.0,
                        WM_POINTERACTIVATE,
                        owner.0 as usize,
                        0,
                        SUBCLASS_ID,
                        0
                    ),
                    PA_NOACTIVATE as isize
                );
            }
            assert_eq!(input_snapshot(), before, "pointer changed input ownership");
            assert!(hide(popup.0 as isize));
            assert_eq!(input_snapshot(), before, "hide changed input ownership");
            // A display notification must not let GPUI resurrect a hidden popup.
            unsafe {
                assert_eq!(SendMessageW(popup.0, WM_DISPLAYCHANGE, 32, 0), 0);
                assert_eq!(IsWindowVisible(popup.0), 0);
            }
            assert_eq!(
                input_snapshot(),
                before,
                "display change changed input ownership"
            );
        }
    }

    #[test]
    fn sizing_edges_and_corners_leave_content_clicks_unchanged() {
        for (x, y, expected) in [
            (1, 1, HTTOPLEFT),
            (399, 1, HTTOPRIGHT),
            (1, 299, HTBOTTOMLEFT),
            (399, 299, HTBOTTOMRIGHT),
            (1, 100, HTLEFT),
            (399, 100, HTRIGHT),
            (100, 1, HTTOP),
            (100, 299, HTBOTTOM),
            (100, 100, HTCLIENT),
        ] {
            assert_eq!(resize_hit_test(x, y, 400, 300, 6), expected as i32);
        }
    }

    #[test]
    fn saved_client_size_round_trips_through_window_frame_conversion() {
        let popup = TestWindow::new(std::ptr::null_mut());
        install(popup.0 as isize).expect("install popup policy");
        assert!(show_at(popup.0 as isize, -32000, -32000, 400, 300));
        let saved = client_size(popup.0 as isize).expect("visible client size");
        let scale = unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(popup.0) } as f32 / 96.;
        let (width, height, _, _) = outer_size_for_client(
            popup.0,
            (saved.0 * scale).round() as i32,
            (saved.1 * scale).round() as i32,
        );
        assert!(hide(popup.0 as isize));
        assert!(show_at(popup.0 as isize, -32000, -32000, width, height));
        assert_eq!(client_size(popup.0 as isize), Some(saved));
        assert!(hide(popup.0 as isize));
    }

    #[test]
    fn invalid_window_has_no_persistable_client_size() {
        assert_eq!(client_size(0), None);
    }

    #[test]
    fn missing_window_cannot_install_policy() {
        assert!(install(0).is_err());
    }
}
