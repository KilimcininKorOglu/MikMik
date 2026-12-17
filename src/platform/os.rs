use crate::util::string_enum;
use std::sync::LazyLock;

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Platform {
        Macos = "macos",
        Windows = "windows",
        Wsl = "wsl",
        Linux = "linux",
        Unknown = "unknown",
    }
}

pub(crate) fn platform() -> Platform {
    static PLATFORM: LazyLock<Platform> = LazyLock::new(|| {
        detect(
            std::env::consts::OS,
            |name| crate::runtime_env::var_os(name).is_some_and(|value| !value.is_empty()),
            || std::fs::read_to_string("/proc/version").ok(),
        )
    });
    *PLATFORM
}

pub(crate) fn detect(os: &str, env_set: impl Fn(&str) -> bool, proc_version: impl FnOnce() -> Option<String>) -> Platform {
    match os {
        "macos" => Platform::Macos,
        "windows" => Platform::Windows,
        "linux" => {
            if env_set("WSL_DISTRO_NAME") || env_set("WSL_INTEROP") {
                return Platform::Wsl;
            }
            match proc_version() {
                Some(version) if kernel_is_wsl(&version.to_lowercase()) => Platform::Wsl,
                _ => Platform::Linux,
            }
        }
        _ => Platform::Unknown,
    }
}

fn kernel_is_wsl(kernel: &str) -> bool {
    kernel.contains("microsoft") || kernel.contains("wsl")
}

pub(crate) fn node_platform() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

pub(crate) fn node_arch() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x64",
        "x86" => "ia32",
        other => other,
    }
}

pub(crate) fn os_version() -> &'static str {
    static VERSION: LazyLock<String> = LazyLock::new(read_os_version);
    &VERSION
}

#[cfg(unix)]
fn read_os_version() -> String {
    let mut info = std::mem::MaybeUninit::<libc::utsname>::uninit();
    // SAFETY: uname fills the structure and NUL-terminates each field on success.
    if unsafe { libc::uname(info.as_mut_ptr()) } != 0 {
        return std::env::consts::OS.to_string();
    }
    // SAFETY: uname returned 0, so the structure is initialized.
    let info = unsafe { info.assume_init() };
    // SAFETY: both fields are NUL-terminated by uname.
    let field = |raw: &[libc::c_char]| unsafe { std::ffi::CStr::from_ptr(raw.as_ptr()) }.to_string_lossy().into_owned();
    format!("{} {}", field(&info.sysname), field(&info.release))
}

#[cfg(windows)]
fn read_os_version() -> String {
    const KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion";
    let product = super::registry::local_machine_string(KEY, "ProductName").unwrap_or_default();
    let major = super::registry::local_machine_dword(KEY, "CurrentMajorVersionNumber");
    let minor = super::registry::local_machine_dword(KEY, "CurrentMinorVersionNumber");
    let build = super::registry::local_machine_string(KEY, "CurrentBuildNumber").and_then(|text| text.trim().parse::<u32>().ok());
    let (major, minor) = match (major, minor) {
        (Some(major), Some(minor)) => (major, minor),
        _ => {
            // Windows before 10 keeps `CurrentVersion` as "6.3".
            let current = super::registry::local_machine_string(KEY, "CurrentVersion").unwrap_or_default();
            let mut parts = current.split('.').map(|part| part.trim().parse::<u32>().unwrap_or(0));
            (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
        }
    };
    let build = build.unwrap_or(0);
    let mut version = if major == 10 && build >= 22000 { product.replacen("Windows 10", "Windows 11", 1) } else { product };
    if let Some(service_pack) = super::registry::local_machine_string(KEY, "CSDVersion").filter(|text| !text.is_empty()) {
        version = format!("{version} {service_pack}");
    }
    format!("{version} {major}.{minor}.{build}")
}

#[cfg(not(any(unix, windows)))]
fn read_os_version() -> String {
    std::env::consts::OS.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wsl_is_named_by_its_environment_before_the_kernel() {
        let none = |_: &str| false;
        assert_eq!(detect("linux", |name| name == "WSL_INTEROP", || None), Platform::Wsl);
        assert_eq!(detect("linux", none, || Some("Linux version 5.15.90.1-Microsoft-standard-WSL2".into())), Platform::Wsl);
        assert_eq!(detect("linux", none, || Some("Linux version 6.8.0-generic".into())), Platform::Linux);
        assert_eq!(detect("windows", none, || None), Platform::Windows);
        assert_eq!(detect("freebsd", none, || None), Platform::Unknown);
    }
}
