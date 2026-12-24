//! What the platform calls ask of the program above them: a line in the debug
//! log and the value of a feature flag. A program that registers nothing, as in
//! the tests, has no log and no flag values.

use serde_json::Value;
use std::sync::OnceLock;

pub struct Host {
    /// Writes a message with its level to the debug log.
    pub log: fn(level: &str, message: &str),
    pub feature: fn(name: &str) -> Option<Value>,
}

static HOST: OnceLock<Host> = OnceLock::new();

/// Registers the functions of the program. Only the first call counts.
pub fn register(host: Host) {
    HOST.get_or_init(|| host);
}

#[cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]
pub(super) fn debug_log(message: &str) {
    log("DEBUG", message);
}

pub(super) fn log(level: &str, message: &str) {
    if let Some(host) = HOST.get() {
        (host.log)(level, message);
    }
}

pub(super) fn feature(name: &str) -> Option<Value> {
    HOST.get().and_then(|host| (host.feature)(name))
}
