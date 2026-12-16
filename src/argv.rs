//! The arguments the process runs with. A claimed warm spare keeps the
//! command line it was started with (`claude bg-spare --bg-spare <claim.sock>`
//! or `claude --preload`), as 2.1.346 does by replacing `process.argv` in
//! place (337@344167285), and runs the claimed arguments instead.

use std::ffi::OsString;
use std::sync::OnceLock;

/// Carries the claimed arguments, as a JSON list of strings, from the spare
/// that took the claim to the image it re-executes into.
pub(crate) const CLAIMED_ARGV: &str = "CLAUDE_BG_SPARE_CLAIMED_ARGV";

static CLAIMED: OnceLock<Vec<OsString>> = OnceLock::new();

/// Takes the claimed arguments out of the environment. Runs first in `main`,
/// while the process has one thread, so nothing it starts inherits them.
pub(crate) fn take_claimed() {
    let Some(value) = std::env::var_os(CLAIMED_ARGV) else { return };
    std::env::remove_var(CLAIMED_ARGV);
    let Some(claimed) = value.to_str().and_then(|text| serde_json::from_str::<Vec<String>>(text).ok()) else { return };
    let program = std::env::args_os().next().unwrap_or_else(|| "claude".into());
    let _ = CLAIMED.set(std::iter::once(program).chain(claimed.into_iter().map(OsString::from)).collect());
}

pub(crate) fn args_os() -> impl DoubleEndedIterator<Item = OsString> {
    let claimed = CLAIMED.get();
    let own = claimed.is_none().then(std::env::args_os);
    claimed.into_iter().flatten().cloned().chain(own.into_iter().flatten())
}

pub(crate) fn args() -> impl DoubleEndedIterator<Item = String> {
    args_os().map(|arg| arg.into_string().unwrap_or_else(|arg| panic!("argument is not valid Unicode: {arg:?}")))
}
