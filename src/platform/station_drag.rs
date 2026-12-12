//! Minimal in-memory OLE data: no Shell item resolution or thumbnail providers.
use std::{
    sync::atomic::{AtomicBool, Ordering},
};
use windows::{
    core::{implement, Error, HRESULT},
    Win32::{
        Foundation::*,
        System::{Com::*, Ole::*, SystemServices::MODIFIERKEYS_FLAGS},
        UI::Shell::SHCreateStdEnumFmtEtc,
    },
};

static ACTIVE: AtomicBool = AtomicBool::new(false);
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

fn format(id: u16) -> FORMATETC {
    FORMATETC {
        cfFormat: id,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

#[implement(IDataObject)]
struct Data {
    format: u16,
    bytes: Vec<u8>,
}
impl Data {
    fn text(text: &str) -> Self {
        Self {
            format: 13,
            bytes: text
                .encode_utf16()
                .chain(Some(0))
                .flat_map(u16::to_le_bytes)
                .collect(),
        }
    }
    fn files(paths: &[std::path::PathBuf]) -> Self {
        use std::os::windows::ffi::OsStrExt;
        // DROPFILES: offset=20, POINT=(0,0), fNC=false, fWide=true.
        let mut bytes = Vec::new();
        for value in [20u32, 0, 0, 0, 1] {
            bytes.extend(value.to_le_bytes());
        }
        for path in paths {
            bytes.extend(path.as_os_str().encode_wide().chain(Some(0)).flat_map(u16::to_le_bytes));
        }
        bytes.extend(0u16.to_le_bytes());
        Self { format: 15, bytes }
    }
}
#[allow(non_snake_case)]
impl IDataObject_Impl for Data_Impl {
    fn GetData(&self, requested: *const FORMATETC) -> windows::core::Result<STGMEDIUM> {
        self.QueryGetData(requested).ok()?;
        unsafe {
            use windows_sys::Win32::System::Memory::*;
            let handle = GlobalAlloc(GMEM_MOVEABLE | GMEM_ZEROINIT, self.bytes.len());
            if handle.is_null() {
                return Err(Error::from_win32());
            }
            let pointer = GlobalLock(handle);
            if pointer.is_null() {
                windows_sys::Win32::Foundation::GlobalFree(handle);
                return Err(Error::from_win32());
            }
            std::ptr::copy_nonoverlapping(self.bytes.as_ptr(), pointer.cast(), self.bytes.len());
            GlobalUnlock(handle);
            Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 {
                    hGlobal: HGLOBAL(handle),
                },
                ..Default::default()
            })
        }
    }
    fn QueryGetData(&self, requested: *const FORMATETC) -> HRESULT {
        let Some(requested) = (unsafe { requested.as_ref() }) else {
            return E_POINTER;
        };
        if requested.cfFormat == self.format
            && requested.tymed & TYMED_HGLOBAL.0 as u32 != 0
            && requested.dwAspect == DVASPECT_CONTENT.0
            && requested.lindex == -1
        {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }
    fn EnumFormatEtc(&self, direction: u32) -> windows::core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(Error::from(E_NOTIMPL));
        }
        unsafe { SHCreateStdEnumFmtEtc(&[format(self.format)]) }
    }
    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows::core::Result<()> {
        Err(Error::from(E_NOTIMPL))
    }
    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        if let Some(out) = unsafe { out.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        DATA_S_SAMEFORMATETC
    }
    fn SetData(
        &self,
        _: *const FORMATETC,
        _: *const STGMEDIUM,
        _: BOOL,
    ) -> windows::core::Result<()> {
        Err(Error::from(E_NOTIMPL))
    }
    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Option<&IAdviseSink>,
    ) -> windows::core::Result<u32> {
        Err(Error::from(OLE_E_ADVISENOTSUPPORTED))
    }
    fn DUnadvise(&self, _: u32) -> windows::core::Result<()> {
        Err(Error::from(OLE_E_ADVISENOTSUPPORTED))
    }
    fn EnumDAdvise(&self) -> windows::core::Result<IEnumSTATDATA> {
        Err(Error::from(OLE_E_ADVISENOTSUPPORTED))
    }
}

#[implement(IDropSource)]
struct Source;
#[allow(non_snake_case)]
impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, escape: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if escape.as_bool() {
            DRAGDROP_S_CANCEL
        } else if keys.0 & 1 == 0 {
            DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }
    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

pub fn drag(paths: &[std::path::PathBuf], text: bool) -> Result<(), String> {
    let path = paths.first().ok_or("没有可拖出的项目")?;
    let data: IDataObject = if text && paths.len() == 1 {
        Data::text(&std::fs::read_to_string(path).map_err(|e| format!("读取文本失败：{e}"))?).into()
    } else {
        Data::files(paths).into()
    };
    unsafe {
        OleInitialize(None).map_err(|e| e.to_string())?;
    }
    struct Guard;
    impl Drop for Guard {
        fn drop(&mut self) {
            ACTIVE.store(false, Ordering::Release);
            crate::services::poll_loop::wake();
            unsafe {
                OleUninitialize();
            }
        }
    }
    let _guard = Guard;
    ACTIVE.store(true, Ordering::Release);
    let source: IDropSource = Source.into();
    let mut effect = DROPEFFECT_NONE;
    unsafe { DoDragDrop(&data, &source, DROPEFFECT_COPY, &mut effect) }
        .ok()
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    #[test]
    fn selected_files_export_all_unicode_paths_in_one_drop_list() {
        let paths = vec![std::path::PathBuf::from(r"C:\资料\甲.txt"), std::path::PathBuf::from(r"D:\资料\乙.png")];
        let object: IDataObject = Data::files(&paths).into();
        unsafe {
            let mut medium = object.GetData(&format(15)).unwrap();
            let drop = medium.u.hGlobal.0;
            assert_eq!(windows_sys::Win32::UI::Shell::DragQueryFileW(drop, u32::MAX, std::ptr::null_mut(), 0), 2);
            for (index, path) in paths.iter().enumerate() {
                let mut name = [0u16; 256];
                let len = windows_sys::Win32::UI::Shell::DragQueryFileW(drop, index as u32, name.as_mut_ptr(), name.len() as u32);
                assert_eq!(String::from_utf16_lossy(&name[..len as usize]), path.to_string_lossy());
            }
            ReleaseStgMedium(&mut medium);
        }
    }

    #[test]
    fn text_exports_unicode_without_a_file_flavor() {
        let object: IDataObject = Data::text("中文\r\n😀").into();
        unsafe {
            assert_eq!(object.QueryGetData(&format(15)), DV_E_FORMATETC);
            let mut medium = object.GetData(&format(13)).unwrap();
            let handle = medium.u.hGlobal.0;
            let ptr = windows_sys::Win32::System::Memory::GlobalLock(handle) as *const u16;
            let units = std::slice::from_raw_parts(ptr, 7);
            assert_eq!(String::from_utf16_lossy(&units[..6]), "中文\r\n😀");
            assert_eq!(units[6], 0);
            windows_sys::Win32::System::Memory::GlobalUnlock(handle);
            ReleaseStgMedium(&mut medium);
        }
    }
    #[test]
    fn files_export_a_unicode_drop_list() {
        let path = Path::new("C:\\资料\\合同.docx");
        let object: IDataObject = Data::files(&[path.to_path_buf()]).into();
        unsafe {
            assert_eq!(object.QueryGetData(&format(13)), DV_E_FORMATETC);
            let mut medium = object.GetData(&format(15)).unwrap();
            let drop = medium.u.hGlobal.0;
            assert_eq!(
                windows_sys::Win32::UI::Shell::DragQueryFileW(
                    drop,
                    u32::MAX,
                    std::ptr::null_mut(),
                    0
                ),
                1
            );
            let mut name = [0u16; 128];
            let len =
                windows_sys::Win32::UI::Shell::DragQueryFileW(drop, 0, name.as_mut_ptr(), 128);
            assert_eq!(
                String::from_utf16_lossy(&name[..len as usize]),
                path.to_str().unwrap()
            );
            ReleaseStgMedium(&mut medium);
        }
    }
}
