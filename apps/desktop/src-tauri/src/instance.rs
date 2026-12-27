//! One auto-reset event per Windows session. Creating it atomically elects
//! the primary process. Later launches signal that process before exiting.
use std::ffi::c_void;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateEventW(
        attributes: *const c_void,
        manual: i32,
        initial: i32,
        name: *const u16,
    ) -> RawHandle;
    fn SetEvent(handle: RawHandle) -> i32;
    fn WaitForSingleObject(handle: RawHandle, timeout: u32) -> u32;
    fn GetLastError() -> u32;
}

pub struct Instance(OwnedHandle);

impl Instance {
    pub fn claim(name: &str, silent: bool) -> io::Result<Option<Self>> {
        const ERROR_ALREADY_EXISTS: u32 = 183;
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: the name is NUL-terminated and lives through CreateEventW.
        // Capture the thread's last error before any other system call.
        let (handle, status) = unsafe {
            let handle = CreateEventW(std::ptr::null(), 0, 0, wide.as_ptr());
            (handle, GetLastError())
        };
        if handle.is_null() {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        // SAFETY: this call owns exactly one non-null event handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(handle) };
        if status == ERROR_ALREADY_EXISTS {
            // SAFETY: owned keeps the handle open during SetEvent.
            if !silent && unsafe { SetEvent(owned.as_raw_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            return Ok(None);
        }
        Ok(Some(Self(owned)))
    }

    fn wait(&self, ms: u32) -> bool {
        // SAFETY: the borrowed handle stays valid for the entire wait.
        unsafe { WaitForSingleObject(self.0.as_raw_handle(), ms) == 0 }
    }

    pub fn listen(self, app: tauri::AppHandle) {
        std::thread::spawn(move || {
            while self.wait(u32::MAX) {
                crate::notify::show_and_focus_main_window(&app);
            }
        });
    }
}

#[test]
fn second_launch_wakes_first_and_silent_launch_does_not() {
    let name = format!("Local\\Transfer.test.{}", std::process::id());
    let primary = Instance::claim(&name, false).unwrap().unwrap();
    assert!(Instance::claim(&name, true).unwrap().is_none());
    assert!(!primary.wait(0));
    assert!(Instance::claim(&name, false).unwrap().is_none());
    assert!(primary.wait(0));
    assert!(!primary.wait(0));
    drop(primary);
    assert!(Instance::claim(&name, false).unwrap().is_some());
}
