use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001B;
const MAXIMUM_REPARSE_DATA_BUFFER_SIZE: usize = 16 * 1024;

pub(crate) fn app_exec_link_target(path: &Path) -> Option<PathBuf> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: `wide` is NUL-terminated; the handle is closed below.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut buffer = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE];
    let mut returned = 0u32;
    // SAFETY: `buffer` is writable for its whole length.
    let ok = unsafe {
        DeviceIoControl(handle, FSCTL_GET_REPARSE_POINT, std::ptr::null(), 0, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut returned, std::ptr::null_mut())
    };
    // SAFETY: `handle` came from CreateFileW and is closed once.
    unsafe { CloseHandle(handle) };
    if ok == 0 {
        return None;
    }
    parse(&buffer[..returned as usize])
}

fn parse(data: &[u8]) -> Option<PathBuf> {
    let tag = u32::from_le_bytes(data.get(0..4)?.try_into().ok()?);
    if tag != IO_REPARSE_TAG_APPEXECLINK {
        return None;
    }
    let count = u32::from_le_bytes(data.get(8..12)?.try_into().ok()?);
    if count < 3 {
        return None;
    }
    let units: Vec<u16> = data.get(12..)?.chunks_exact(2).map(|pair| u16::from_le_bytes([pair[0], pair[1]])).collect();
    let target = units.split(|&unit| unit == 0).nth(2)?;
    (!target.is_empty()).then(|| PathBuf::from(std::ffi::OsString::from_wide(target)))
}
