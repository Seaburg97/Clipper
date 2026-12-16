//! Shared timing for UI work and coalesced background notifications.
use std::{
    future::{poll_fn, Future},
    pin::pin,
    sync::OnceLock,
    task::Poll,
    time::Instant,
};

pub const POLL_INTERVAL_MS: u64 = 200;

static WAKE: OnceLock<(async_channel::Sender<()>, async_channel::Receiver<()>)> = OnceLock::new();
fn channel() -> &'static (async_channel::Sender<()>, async_channel::Receiver<()>) {
    WAKE.get_or_init(|| async_channel::bounded(1))
}
static SYSTEM_CHANGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
#[cfg(target_os = "windows")]
pub fn wake_system() {
    SYSTEM_CHANGED.store(true, std::sync::atomic::Ordering::Release);
    wake();
}
pub fn take_system_changed() -> bool {
    SYSTEM_CHANGED.swap(false, std::sync::atomic::Ordering::AcqRel)
}
/// Multiple publications before the UI wakes need only one notification.
pub fn wake() {
    let _ = channel().0.try_send(());
}
/// Consume the one coalesced wake already covered by the upcoming dispatch.
pub fn drain() {
    let _ = channel().1.try_recv();
}

pub async fn wait(deadline: Option<Instant>) {
    let receive = pin!(channel().1.recv());
    if let Some(deadline) = deadline {
        let timer = pin!(gpui::Timer::after(
            deadline.saturating_duration_since(Instant::now())
        ));
        let mut receive = receive;
        let mut timer = timer;
        poll_fn(|cx| {
            if receive.as_mut().poll(cx).is_ready() || timer.as_mut().poll(cx).is_ready() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        })
        .await;
    } else {
        let _ = receive.await;
    }
}
/// Publish results even when a background operation exits through an error path.
pub struct WakeOnDrop;
impl Drop for WakeOnDrop {
    fn drop(&mut self) {
        wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_wait_stays_pending_and_publications_are_coalesced() {
        while channel().1.try_recv().is_ok() {}
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let mut idle = pin!(wait(None));
        assert!(idle.as_mut().poll(&mut context).is_pending());
        for _ in 0..100 {
            wake();
        }
        assert_eq!(channel().1.len(), 1);
        assert!(idle.as_mut().poll(&mut context).is_ready());
        let mut idle = pin!(wait(None));
        assert!(idle.as_mut().poll(&mut context).is_pending());
        wake();
        assert!(idle.as_mut().poll(&mut context).is_ready());
    }
}

/// Windows signals saved external-editor files directly; the thread sleeps in
/// the kernel until this directory changes, rather than checking file stamps.
#[cfg(target_os = "windows")]
pub fn watch_editor_directory(path: &std::path::Path) {
    use windows_sys::Win32::{
        Foundation::INVALID_HANDLE_VALUE,
        Storage::FileSystem::{
            FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
            FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE, FILE_NOTIFY_CHANGE_SIZE,
        },
        System::Threading::{WaitForSingleObject, INFINITE},
    };
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let path: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let handle = unsafe {
            FindFirstChangeNotificationW(
                path.as_ptr(),
                0,
                FILE_NOTIFY_CHANGE_LAST_WRITE
                    | FILE_NOTIFY_CHANGE_SIZE
                    | FILE_NOTIFY_CHANGE_FILE_NAME,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            log::error!(
                "cannot watch external editor directory: {}",
                std::io::Error::last_os_error()
            );
            return;
        }
        let handle = handle as usize;
        std::thread::spawn(move || unsafe {
            let handle = handle as windows_sys::Win32::Foundation::HANDLE;
            while WaitForSingleObject(handle, INFINITE) == 0 {
                let armed = FindNextChangeNotification(handle) != 0;
                wake();
                if !armed {
                    break;
                }
            }
            FindCloseChangeNotification(handle);
        });
    });
}
