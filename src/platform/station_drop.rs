//! Native files/Unicode-text drop receiver. COM callbacks only enqueue data;
//! GPUI consumes the queue on its own event loop to avoid native re-entry.
use async_channel::Sender;
use std::{
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

pub enum Payload {
    Paths(Vec<PathBuf>),
    Text(String),
}

#[cfg(target_os = "windows")]
mod native {
    use super::*;
    use windows::{
        core::implement,
        Win32::{
            Foundation::{HWND, POINTL},
            System::{
                Com::{IDataObject, DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL},
                Ole::{
                    IDropTarget, IDropTarget_Impl, RegisterDragDrop, ReleaseStgMedium,
                    RevokeDragDrop, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE,
                },
                SystemServices::MODIFIERKEYS_FLAGS,
            },
        },
    };
    fn format(id: u16) -> FORMATETC {
        FORMATETC {
            cfFormat: id,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }
    fn html_format() -> u16 {
        static FORMAT: std::sync::OnceLock<u16> = std::sync::OnceLock::new();
        *FORMAT.get_or_init(|| {
            let name: Vec<u16> = "HTML Format\0".encode_utf16().collect();
            unsafe { windows_sys::Win32::System::DataExchange::RegisterClipboardFormatW(name.as_ptr()) as u16 }
        })
    }

    fn accepts(data: &IDataObject) -> bool {
        unsafe {
            data.QueryGetData(&format(15)) == windows::core::HRESULT(0)
                || data.QueryGetData(&format(13)) == windows::core::HRESULT(0)
                || (html_format() != 0 && data.QueryGetData(&format(html_format())) == windows::core::HRESULT(0))
        }
    }
    fn extract(data: &IDataObject) -> windows::core::Result<Payload> {
        unsafe {
            if data.QueryGetData(&format(15)) == windows::core::HRESULT(0) {
                if let Ok(mut medium) = data.GetData(&format(15)) {
                    let hdrop = medium.u.hGlobal.0 as _;
                    let count = windows_sys::Win32::UI::Shell::DragQueryFileW(
                        hdrop,
                        u32::MAX,
                        std::ptr::null_mut(),
                        0,
                    );
                    let mut paths = Vec::new();
                    for i in 0..count.min(1000) {
                        let len = windows_sys::Win32::UI::Shell::DragQueryFileW(
                            hdrop,
                            i,
                            std::ptr::null_mut(),
                            0,
                        );
                        if len > 32768 {
                            continue;
                        }
                        let mut buffer = vec![0u16; len as usize + 1];
                        let n = windows_sys::Win32::UI::Shell::DragQueryFileW(
                            hdrop,
                            i,
                            buffer.as_mut_ptr(),
                            buffer.len() as u32,
                        );
                        use std::os::windows::ffi::OsStringExt;
                        paths.push(PathBuf::from(std::ffi::OsString::from_wide(
                            &buffer[..n as usize],
                        )));
                    }
                    ReleaseStgMedium(&mut medium);
                    if !paths.is_empty() {
                        return Ok(Payload::Paths(paths));
                    }
                }
            }
            let plain = read_text_format(data, 13, true);
            if let Some(text) = plain.as_ref().filter(|text| !text.trim().is_empty()) {
                if text.chars().count() != 256 {
                    return Ok(Payload::Text(text.clone()));
                }
            }
            let plain = plain.filter(|text| !text.trim().is_empty());
            // Some drag sources supply a 256-character plain-text preview
            // alongside the full HTML selection. Require a matching prefix.
            if html_format() != 0 {
                if let Some(html) = read_text_format(data, html_format(), false) {
                    let text = crate::core::html_text::visible_text(&html);
                    let normalized = |value: &str| value.split_whitespace().collect::<Vec<_>>().join(" ");
                    let candidate = normalized(&text);
                    if !candidate.is_empty() && plain.as_ref().is_none_or(|plain| {
                        let prefix = normalized(plain);
                        !prefix.is_empty() && candidate.len() > prefix.len() && candidate.starts_with(&prefix)
                    }) {
                        return Ok(Payload::Text(text));
                    }
                }
            }
            plain.map(Payload::Text).ok_or_else(|| windows::core::Error::from_win32())
        }
    }

    fn read_text_format(data: &IDataObject, id: u16, unicode: bool) -> Option<String> {
        unsafe {
            let mut medium = data.GetData(&format(id)).ok()?;
            let handle = medium.u.hGlobal.0 as _;
            let bytes = windows_sys::Win32::System::Memory::GlobalSize(handle);
            let pointer = windows_sys::Win32::System::Memory::GlobalLock(handle) as *const u8;
            let text = if pointer.is_null() || bytes > 16 * 1024 * 1024 {
                None
            } else if unicode {
                let units = std::slice::from_raw_parts(pointer.cast::<u16>(), bytes / 2);
                let len = units.iter().position(|&c| c == 0).unwrap_or(units.len());
                Some(String::from_utf16_lossy(&units[..len]))
            } else {
                let bytes = std::slice::from_raw_parts(pointer, bytes);
                let len = bytes.iter().position(|&c| c == 0).unwrap_or(bytes.len());
                std::str::from_utf8(&bytes[..len]).ok().map(str::to_owned)
            };
            if !pointer.is_null() {
                let _ = windows_sys::Win32::System::Memory::GlobalUnlock(handle);
            }
            ReleaseStgMedium(&mut medium);
            text
        }
    }
    #[implement(IDropTarget)]
    struct Receiver {
        sender: Sender<Payload>,
        enabled: Arc<AtomicBool>,
        accepted: AtomicBool,
    }
    #[allow(non_snake_case)]
    impl IDropTarget_Impl for Receiver_Impl {
        fn DragEnter(
            &self,
            data: Option<&IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            let accept = self.enabled.load(Ordering::Relaxed) && data.is_some_and(accepts);
            self.accepted.store(accept, Ordering::Relaxed);
            unsafe {
                *effect = if accept {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
            Ok(())
        }
        fn DragOver(
            &self,
            _: MODIFIERKEYS_FLAGS,
            _: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            unsafe {
                *effect = if self.accepted.load(Ordering::Relaxed)
                    && self.enabled.load(Ordering::Relaxed)
                {
                    DROPEFFECT_COPY
                } else {
                    DROPEFFECT_NONE
                };
            }
            Ok(())
        }
        fn DragLeave(&self) -> windows::core::Result<()> {
            self.accepted.store(false, Ordering::Relaxed);
            Ok(())
        }
        fn Drop(
            &self,
            data: Option<&IDataObject>,
            _: MODIFIERKEYS_FLAGS,
            _: &POINTL,
            effect: *mut DROPEFFECT,
        ) -> windows::core::Result<()> {
            unsafe {
                *effect = DROPEFFECT_NONE;
            }
            if self.enabled.load(Ordering::Relaxed) {
                if let Some(data) = data {
                    if let Ok(payload) = extract(data) {
                        if self.sender.try_send(payload).is_ok() {
                            unsafe {
                                *effect = DROPEFFECT_COPY;
                            }
                        }
                    }
                }
            }
            Ok(())
        }
    }
    pub struct Registration {
        hwnd: HWND,
        _target: IDropTarget,
    }
    impl Drop for Registration {
        fn drop(&mut self) {
            unsafe {
                let _ = RevokeDragDrop(self.hwnd);
            }
        }
    }
    pub fn install(
        hwnd: isize,
        sender: Sender<Payload>,
        enabled: Arc<AtomicBool>,
    ) -> Result<Registration, String> {
        let hwnd = HWND(hwnd as _);
        let target: IDropTarget = Receiver {
            sender,
            enabled,
            accepted: AtomicBool::new(false),
        }
        .into();
        unsafe {
            let _ = RevokeDragDrop(hwnd);
            RegisterDragDrop(hwnd, &target).map_err(|e| e.to_string())?;
        }
        Ok(Registration {
            hwnd,
            _target: target,
        })
    }
    #[cfg(test)]
    mod tests {
        use super::*;
        #[test]
        fn native_unicode_drop_queues_text_without_using_the_system_clipboard() {
            std::thread::spawn(|| unsafe {
                use std::mem::ManuallyDrop;
                use windows::Win32::{
                    Foundation::HGLOBAL,
                    System::{
                        Com::{STGMEDIUM, STGMEDIUM_0},
                        Ole::{OleInitialize, OleUninitialize},
                    },
                    UI::Shell::SHCreateDataObject,
                };
                OleInitialize(None).unwrap();
                struct Guard;
                impl Drop for Guard {
                    fn drop(&mut self) {
                        unsafe {
                            OleUninitialize();
                        }
                    }
                }
                let _guard = Guard;
                let data: IDataObject =
                    SHCreateDataObject(None, None, None::<&IDataObject>).unwrap();
                let text = "拖入中文文本\r\n保留换行 😀".repeat(300) + "\r\n末尾标记";
                let units: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                let memory = windows_sys::Win32::System::Memory::GlobalAlloc(2, units.len() * 2);
                assert!(!memory.is_null());
                let pointer = windows_sys::Win32::System::Memory::GlobalLock(memory) as *mut u16;
                assert!(!pointer.is_null());
                std::ptr::copy_nonoverlapping(units.as_ptr(), pointer, units.len());
                windows_sys::Win32::System::Memory::GlobalUnlock(memory);
                let medium = STGMEDIUM {
                    tymed: TYMED_HGLOBAL.0 as u32,
                    u: STGMEDIUM_0 {
                        hGlobal: HGLOBAL(memory as _),
                    },
                    pUnkForRelease: ManuallyDrop::new(None),
                };
                data.SetData(&format(13), &medium, true).unwrap();
                match extract(&data).unwrap() {
                    Payload::Text(value) => assert_eq!(value, text),
                    _ => panic!("expected Unicode data"),
                }
                let (sender, receiver) = async_channel::unbounded();
                let enabled = Arc::new(AtomicBool::new(true));
                let target: IDropTarget = Receiver {
                    sender,
                    enabled: enabled.clone(),
                    accepted: AtomicBool::new(false),
                }
                .into();
                let mut effect = DROPEFFECT_COPY;
                target
                    .DragEnter(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)
                    .unwrap();
                assert_eq!(effect, DROPEFFECT_COPY);
                target
                    .Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)
                    .unwrap();
                match receiver.try_recv().unwrap() {
                    Payload::Text(value) => assert_eq!(value, text),
                    _ => panic!("expected text"),
                }
                enabled.store(false, Ordering::Relaxed);
                target
                    .Drop(&data, MODIFIERKEYS_FLAGS(0), POINTL::default(), &mut effect)
                    .unwrap();
                assert!(receiver.try_recv().is_err());
            })
            .join()
            .unwrap();
        }
    }
}
#[cfg(target_os = "windows")]
pub use native::{install, Registration};
