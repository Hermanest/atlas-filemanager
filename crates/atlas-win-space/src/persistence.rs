//! Cross-process ownership of Atlas configuration writes.
use std::{io, marker::PhantomData, rc::Rc};
use windows_sys::Win32::{
    Foundation::{CloseHandle, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0},
    Storage::FileSystem::{
        MoveFileExW, MOVEFILE_COPY_ALLOWED, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    },
    System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject},
};

/// Replace `to` with `from`, letting Windows copy when a plain rename is refused.
/// MSIX AppData virtualization reports ERROR_NOT_SAME_DEVICE (17) for renames
/// inside the redirected config dir, so a rename-only replace never succeeds there.
pub fn replace_file_copy_allowed(from: &std::path::Path, to: &std::path::Path) -> io::Result<()> {
    let from = super::wide(from.as_os_str());
    let to = super::wide(to.as_os_str());
    let flags = MOVEFILE_REPLACE_EXISTING | MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH;
    // SAFETY: both paths are NUL-terminated UTF-16 buffers that outlive the call.
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), flags) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// A Win32 mutex must be released by the thread that acquired it.
pub struct ConfigWriteGuard {
    handle: HANDLE,
    _same_thread: PhantomData<Rc<()>>,
}

impl ConfigWriteGuard {
    pub fn acquire() -> io::Result<Self> {
        let name = super::wide(std::ffi::OsStr::new(r"Local\AtlasConfigMutex"));
        // SAFETY: name is NUL terminated and no security descriptor is supplied.
        let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
        if handle == 0 {
            return Err(io::Error::last_os_error());
        }
        // Abandoned ownership is recoverable: writes replace complete JSON files.
        let wait = unsafe { WaitForSingleObject(handle, 30_000) };
        if wait != WAIT_OBJECT_0 && wait != WAIT_ABANDONED {
            let error = if wait == 258 {
                io::Error::new(io::ErrorKind::TimedOut, "Atlas config mutex timeout")
            } else {
                io::Error::last_os_error()
            };
            unsafe { CloseHandle(handle) };
            return Err(error);
        }
        Ok(Self {
            handle,
            _same_thread: PhantomData,
        })
    }
}

impl Drop for ConfigWriteGuard {
    fn drop(&mut self) {
        unsafe {
            ReleaseMutex(self.handle);
            CloseHandle(self.handle);
        }
    }
}
