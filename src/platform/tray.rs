//! --- System tray - platform implementation using tray-icon ---

use tray_icon::{
    menu::{Menu, MenuEvent, MenuItem},
    Icon, TrayIcon, TrayIconBuilder, TrayIconEvent,
};

static TRAY_EVENTS: std::sync::Mutex<std::collections::VecDeque<TrayIconEvent>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
static MENU_EVENTS: std::sync::Mutex<std::collections::VecDeque<MenuEvent>> =
    std::sync::Mutex::new(std::collections::VecDeque::new());
pub fn install_event_wake() {
    TrayIconEvent::set_event_handler(Some(|event| {
        TRAY_EVENTS.lock().unwrap_or_else(|e| e.into_inner()).push_back(event);
        crate::services::poll_loop::wake();
    }));
    MenuEvent::set_event_handler(Some(|event| {
        MENU_EVENTS.lock().unwrap_or_else(|e| e.into_inner()).push_back(event);
        crate::services::poll_loop::wake();
    }));
}

/// Tray action events
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TrayAction {
    Show,
    OpenSettings,
    Restart,
    Quit,
    BallHelp,
}

use crate::core::i18n_keys::I18nKey;

#[cfg(target_os = "windows")]
#[derive(Clone, Copy)]
struct SharedPopup {
    handle: isize,
    commands: [u32; 4],
}

#[cfg(target_os = "windows")]
thread_local! {
    static SHARED_MENU: std::cell::Cell<Option<SharedPopup>> = const { std::cell::Cell::new(None) };
}

#[cfg(target_os = "windows")]
static SHARED_ACTION: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Called from a posted native window message, outside GPUI entity updates.
#[cfg(target_os = "windows")]
pub fn show_shared_menu(hwnd: isize, show_help: bool) {
    use windows_sys::Win32::{Foundation::POINT, UI::WindowsAndMessaging::*};
    if let Some(menu) = SHARED_MENU.with(|menu| menu.get()) {
        // Handle and command IDs were cached during creation. Do not borrow
        // muda across TrackPopupMenu's nested loop: another right click (even
        // on the tray itself) must not collide with a RefCell mutable borrow.
        let mut handle = menu.handle as _;
        const HELP_ID: usize = 0x7fff_fff0;
        unsafe {
            // Own a separate popup for the ball; never mutate muda's live menu.
            if show_help {
                handle = CreatePopupMenu();
                if handle.is_null() {
                    return;
                }
                for (command, label) in menu.commands.iter().skip(1).zip([
                    I18nKey::TraySettings.text(),
                    I18nKey::TrayRestart.text(),
                ]) {
                    let label: Vec<u16> = label.encode_utf16().chain(Some(0)).collect();
                    AppendMenuW(handle, MF_STRING, *command as usize, label.as_ptr());
                }
                AppendMenuW(handle, MF_SEPARATOR, 0, std::ptr::null());
                let label: Vec<u16> = "帮助\0".encode_utf16().collect();
                AppendMenuW(handle, MF_STRING, HELP_ID, label.as_ptr());
                let quit_label: Vec<u16> = I18nKey::TrayQuit.text().encode_utf16().chain(Some(0)).collect();
                AppendMenuW(handle, MF_STRING, menu.commands[3] as usize, quit_label.as_ptr());
            }
            let mut point: POINT = std::mem::zeroed();
            if GetCursorPos(&mut point) == 0 {
                if show_help {
                    DestroyMenu(handle);
                }
                return;
            }
            SetForegroundWindow(hwnd as _);
            let selected = TrackPopupMenuEx(
                handle,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                hwnd as _,
                std::ptr::null(),
            );
            if selected != 0 {
                if show_help && selected as usize == HELP_ID {
                    SHARED_ACTION.store(5, std::sync::atomic::Ordering::Release);
                    crate::services::poll_loop::wake();
                } else if let Some(index) = menu.commands.iter().position(|&id| id == selected as u32)
                {
                    SHARED_ACTION.store(index as u8 + 1, std::sync::atomic::Ordering::Release);
                    crate::services::poll_loop::wake();
                }
            }
            if show_help {
                DestroyMenu(handle);
            }
            PostMessageW(hwnd as _, WM_NULL, 0, 0);
        }
    }
}

/// System tray manager
pub struct TrayManager {
    #[allow(dead_code)]
    tray: TrayIcon,
    /// Keep menu item objects alive — dropping them may invalidate
    /// internal muda references and cause menu text to disappear.
    #[allow(dead_code)]
    _items: [MenuItem; 4],
    show_id: tray_icon::menu::MenuId,
    settings_id: tray_icon::menu::MenuId,
    restart_id: tray_icon::menu::MenuId,
    quit_id: tray_icon::menu::MenuId,
}

impl TrayManager {
    pub fn set_visible(&self, visible: bool) {
        if let Err(error) = self.tray.set_visible(visible) {
            log::warn!("tray visibility: {error}");
        }
    }
    pub fn new() -> Self {
        let icon = create_icon();

        let menu = Menu::new();

        // --- Existing functional menu items ---
        let show_item = MenuItem::new(I18nKey::TrayShow.text(), true, None);
        let settings_item = MenuItem::new(I18nKey::TraySettings.text(), true, None);
        let restart_item = MenuItem::new(I18nKey::TrayRestart.text(), true, None);
        let quit_item = MenuItem::new(I18nKey::TrayQuit.text(), true, None);

        let show_id = show_item.id().clone();
        let settings_id = settings_item.id().clone();
        let restart_id = restart_item.id().clone();
        let quit_id = quit_item.id().clone();

        menu.append_items(&[&show_item, &settings_item, &restart_item, &quit_item])
            .unwrap();

        #[cfg(target_os = "windows")]
        {
            use tray_icon::menu::ContextMenu;
            let handle = menu.hpopupmenu();
            let commands = [0, 1, 2, 3].map(|index| unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::GetMenuItemID(handle as _, index)
            });
            SHARED_MENU.with(|shared| shared.set(Some(SharedPopup { handle, commands })));
        }

        let tray = TrayIconBuilder::new()
            .with_icon(icon)
            .with_menu(Box::new(menu))
            .with_tooltip("Clippi")
            .build()
            .unwrap();

        Self {
            tray,
            _items: [show_item, settings_item, restart_item, quit_item],
            show_id,
            settings_id,
            restart_id,
            quit_id,
        }
    }

    /// Poll for tray events - call this from main thread
    pub fn poll(&self) -> Option<TrayAction> {
        #[cfg(target_os = "windows")]
        match SHARED_ACTION.swap(0, std::sync::atomic::Ordering::AcqRel) {
            1 => return Some(TrayAction::Show),
            2 => return Some(TrayAction::OpenSettings),
            3 => return Some(TrayAction::Restart),
            4 => return Some(TrayAction::Quit),
            5 => return Some(TrayAction::BallHelp),
            _ => {}
        }
        // --- Check double-click ---
        while let Some(event) = TRAY_EVENTS.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
            if let TrayIconEvent::DoubleClick { .. } = event {
                return Some(TrayAction::Show);
            }
        }

        // --- Check menu events ---
        while let Some(event) = MENU_EVENTS.lock().unwrap_or_else(|e| e.into_inner()).pop_front() {
            if event.id == self.show_id {
                return Some(TrayAction::Show);
            }
            if event.id == self.settings_id {
                return Some(TrayAction::OpenSettings);
            }
            if event.id == self.restart_id {
                return Some(TrayAction::Restart);
            }
            if event.id == self.quit_id {
                return Some(TrayAction::Quit);
            }
        }

        None
    }
}

fn create_icon() -> Icon {
    #[cfg(target_os = "windows")]
    let icon_bytes = include_bytes!("../../assets/LOGO_notext.ico");
    #[cfg(target_os = "macos")]
    let icon_bytes = include_bytes!("../../assets/LOGO_notext.png");
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let icon_bytes = include_bytes!("../../assets/LOGO_notext.png");

    let img = image::load_from_memory(icon_bytes).expect("Failed to load logo icon");
    let rgba = img.to_rgba8();
    let (width, height) = rgba.dimensions();
    Icon::from_rgba(rgba.into_raw(), width, height).expect("Failed to create icon from RGBA")
}
