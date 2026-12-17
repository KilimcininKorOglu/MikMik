use std::path::PathBuf;

pub(crate) fn temp_base() -> PathBuf {
    if let Some(dir) = crate::runtime_env::var_os("CLAUDE_CODE_TMPDIR").filter(|value| !value.is_empty()) {
        return long_temp_path(PathBuf::from(dir));
    }
    if cfg!(target_os = "macos") { PathBuf::from("/tmp") } else { tmpdir() }
}

pub(crate) fn tmpdir() -> PathBuf {
    let get = |name: &str| crate::runtime_env::var(name).ok().filter(|value| !value.is_empty());
    if cfg!(windows) {
        let path = get("TEMP")
            .or_else(|| get("TMP"))
            .unwrap_or_else(|| format!("{}\\temp", get("SystemRoot").or_else(|| get("windir")).unwrap_or_else(|| "undefined".into())));
        let trimmed = if path.len() > 1 && path.ends_with('\\') && !path.ends_with(":\\") { &path[..path.len() - 1] } else { &path[..] };
        return long_temp_path(PathBuf::from(trimmed));
    }
    let path = get("TMPDIR").or_else(|| get("TMP")).or_else(|| get("TEMP")).unwrap_or_else(|| "/tmp".into());
    let trimmed = if path.len() > 1 && path.ends_with('/') { &path[..path.len() - 1] } else { &path[..] };
    PathBuf::from(trimmed)
}

#[cfg(not(windows))]
fn long_temp_path(path: PathBuf) -> PathBuf {
    path
}

#[cfg(any(windows, test))]
fn short_local_temp(path: &str) -> bool {
    path.contains('~') && super::shell::drive_rooted(path)
}

#[test]
fn windows_temp_expansion_skips_unc_and_drive_relative_paths() {
    assert!(short_local_temp(r"C:\Users\LONGNA~1\AppData\Local\Temp"));
    for path in [r"\\server\share\LONGNA~1", r"C:LONGNA~1", r"C:\Temp", r"\\?\C:\LONGNA~1"] {
        assert!(!short_local_temp(path));
    }
}

// Expand the spelling only. Canonicalization would also follow junctions,
// changing the path hooks and permission rules are asked to match.
#[cfg(windows)]
fn long_temp_path(path: PathBuf) -> PathBuf {
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetLongPathNameW;

    if !path.to_str().is_some_and(short_local_temp) {
        return path;
    }
    let input: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut output = [0u16; 260];
    // SAFETY: input is NUL-terminated and each call passes its actual
    // buffer length. On overflow Windows counts the terminator too.
    let len = unsafe { GetLongPathNameW(input.as_ptr(), output.as_mut_ptr(), output.len() as u32) } as usize;
    if len == 0 {
        return path;
    }
    if len < output.len() {
        return OsString::from_wide(&output[..len]).into();
    }
    let mut large = vec![0u16; len];
    let written = unsafe { GetLongPathNameW(input.as_ptr(), large.as_mut_ptr(), len as u32) } as usize;
    if written == 0 || written >= len {
        return path;
    }
    OsString::from_wide(&large[..written]).into()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use windows_sys::Win32::Storage::FileSystem::GetShortPathNameW;

    #[test]
    fn temp_short_alias_expands_without_redirecting_missing_or_remote_paths() {
        for name in [r"\\server\share\EXAMPL~1", r"C:\MISSING~1\no-such-temp-dir", r"C:\Temp"] {
            assert_eq!(long_temp_path(name.into()), PathBuf::from(name));
        }
        let dir = long_temp_path(std::env::temp_dir()).join(format!("Long Temp Folder {}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let input: Vec<_> = dir.as_os_str().encode_wide().chain([0]).collect();
        let mut short = vec![0u16; 32768];
        // A volume without short names returns the original long name.
        let len = unsafe { GetShortPathNameW(input.as_ptr(), short.as_mut_ptr(), short.len() as u32) } as usize;
        assert!(len > 0 && len < short.len());
        let expanded = long_temp_path(OsString::from_wide(&short[..len]).into());
        std::fs::remove_dir(&dir).unwrap();
        assert_eq!(expanded, dir);
    }
}
