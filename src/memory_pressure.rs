use crate::util::string_enum;
use std::sync::LazyLock;

use tokio::sync::broadcast;

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Level {
        Normal = "normal",
        Warning = "warning",
        Critical = "critical",
    }
}

impl Level {
    fn from_bits(bits: usize) -> Option<Level> {
        if bits & 4 != 0 {
            Some(Level::Critical)
        } else if bits & 2 != 0 {
            Some(Level::Warning)
        } else if bits & 1 != 0 {
            Some(Level::Normal)
        } else {
            None
        }
    }
}

static WATCHER: LazyLock<Option<broadcast::Sender<Level>>> = LazyLock::new(native::install);

pub fn subscribe() -> Option<broadcast::Receiver<Level>> {
    WATCHER.as_ref().map(broadcast::Sender::subscribe)
}

fn raise(level: Level) {
    if let Some(sender) = WATCHER.as_ref() {
        let _ = sender.send(level);
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::ffi::c_void;

    use tokio::sync::broadcast;

    use super::Level;

    #[repr(C)]
    struct SourceType {
        _opaque: [u8; 0],
    }

    extern "C" {
        static _dispatch_source_type_memorypressure: SourceType;
        fn dispatch_get_global_queue(identifier: isize, flags: usize) -> *mut c_void;
        fn dispatch_source_create(kind: *const SourceType, handle: usize, mask: usize, queue: *mut c_void) -> *mut c_void;
        fn dispatch_set_context(object: *mut c_void, context: *mut c_void);
        fn dispatch_source_set_event_handler_f(source: *mut c_void, handler: extern "C" fn(*mut c_void));
        fn dispatch_source_get_data(source: *mut c_void) -> usize;
        fn dispatch_resume(object: *mut c_void);
    }

    const ALL_LEVELS: usize = 1 | 2 | 4;
    const UTILITY: isize = 0x11;

    extern "C" fn fired(source: *mut c_void) {
        // SAFETY: the context is the live source this handler belongs to.
        let bits = unsafe { dispatch_source_get_data(source) };
        if let Some(level) = Level::from_bits(bits) {
            super::raise(level);
        }
    }

    pub(super) fn install() -> Option<broadcast::Sender<Level>> {
        let (sender, _) = broadcast::channel(16);
        // SAFETY: plain libdispatch calls; the source is never released, so
        // the context handed to its handler stays valid.
        unsafe {
            let queue = dispatch_get_global_queue(UTILITY, 0);
            let source = dispatch_source_create(&_dispatch_source_type_memorypressure, 0, ALL_LEVELS, queue);
            if source.is_null() {
                return None;
            }
            dispatch_set_context(source, source);
            dispatch_source_set_event_handler_f(source, fired);
            dispatch_resume(source);
        }
        Some(sender)
    }
}

#[cfg(not(target_os = "macos"))]
mod native {
    use tokio::sync::broadcast;

    use super::Level;

    pub(super) fn install() -> Option<broadcast::Sender<Level>> {
        None
    }
}

const SCARCE_SHARE: f64 = 0.1;
const SCARCE_GIB: u64 = 4;

pub fn scarcity() -> (bool, String) {
    let platform = crate::terminal_io::platform();
    if platform != "linux" && platform != "wsl" {
        return (true, format!("{platform}: kernel verdict taken as is"));
    }
    match std::fs::read_to_string("/proc/meminfo") {
        Ok(text) => scarcity_of(&text),
        Err(error) => {
            let code = if crate::platform::errno(&error).is_some() { crate::node_path::error_code(&error) } else { "unknown error".into() };
            (false, format!("/proc/meminfo unreadable ({code})"))
        }
    }
}

fn scarcity_of(meminfo: &str) -> (bool, String) {
    let field = |name: &str| {
        meminfo.lines().find_map(|line| {
            let rest = line.strip_prefix(name)?.strip_prefix(':')?.trim_start();
            let digits = rest.strip_suffix(" kB")?;
            (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then(|| digits.parse::<u64>().ok()).flatten()
        })
    };
    let (Some(total), Some(available)) = (field("MemTotal").filter(|total| *total > 0), field("MemAvailable")) else {
        return (false, "/proc/meminfo unparseable".into());
    };
    let scarce = (available as f64) / (total as f64) < SCARCE_SHARE && available < SCARCE_GIB * 1024 * 1024;
    (scarce, format!("MemAvailable {available} kB of {total} kB; scarce is under {}% and under {SCARCE_GIB} GiB", (SCARCE_SHARE * 100.0).round() as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_bits_name_the_highest_level() {
        assert_eq!(Level::from_bits(4), Some(Level::Critical));
        assert_eq!(Level::from_bits(2 | 1), Some(Level::Warning));
        assert_eq!(Level::from_bits(1), Some(Level::Normal));
        assert_eq!(Level::from_bits(0), None);
        assert_eq!(Level::Warning.as_str(), "warning");
    }

    #[test]
    fn meminfo_scarcity_needs_both_share_and_size() {
        let meminfo = |total: u64, available: u64| format!("MemTotal:       {total} kB\nMemFree:  1 kB\nMemAvailable:   {available} kB\n");
        let (scarce, detail) = scarcity_of(&meminfo(16_000_000, 1_000_000));
        assert!(scarce);
        assert_eq!(detail, "MemAvailable 1000000 kB of 16000000 kB; scarce is under 10% and under 4 GiB");
        assert!(!scarcity_of(&meminfo(64_000_000_000, 5_000_000)).0);
        assert!(!scarcity_of(&meminfo(8_000_000, 2_000_000)).0);
        assert_eq!(scarcity_of("MemFree: 1 kB\n"), (false, "/proc/meminfo unparseable".into()));
    }
}
