//! Session environment over the immutable process environment. Rust's environment
//! lock cannot protect concurrent libc readers. Keep removals as tombstones so
//! children cannot accidentally inherit the original value (including secrets).

use parking_lot::RwLock;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::env::VarError;
use std::ffi::{OsStr, OsString};
use std::process::Command;

type Changes = BTreeMap<OsString, Option<OsString>>;
static CHANGES: RwLock<Changes> = RwLock::new(BTreeMap::new());

#[cfg(not(windows))]
fn key(name: &OsStr) -> Cow<'_, OsStr> {
    Cow::Borrowed(name)
}

#[cfg(windows)]
fn key(name: &OsStr) -> Cow<'_, OsStr> {
    // Command and GetEnvironmentVariableW both match names case-insensitively.
    Cow::Owned(name.to_str().map_or_else(|| name.to_ascii_uppercase(), |s| s.to_uppercase().into()))
}

fn lookup(changes: &Changes, name: &OsStr) -> Option<OsString> {
    match changes.get(&*key(name)) {
        Some(value) => value.clone(),
        None => std::env::var_os(name),
    }
}

pub(crate) fn var_os(name: impl AsRef<OsStr>) -> Option<OsString> {
    lookup(&CHANGES.read(), name.as_ref())
}

pub(crate) fn var(name: impl AsRef<OsStr>) -> Result<String, VarError> {
    var_os(name).ok_or(VarError::NotPresent)?.into_string().map_err(VarError::NotUnicode)
}

pub(crate) fn temp_dir() -> std::path::PathBuf {
    #[cfg(unix)]
    if let Some(value) = CHANGES.read().get(OsStr::new("TMPDIR")) {
        return value.as_deref().unwrap_or(OsStr::new("/tmp")).into();
    }
    #[cfg(windows)]
    {
        let changes = CHANGES.read();
        let names = ["TMP", "TEMP", "USERPROFILE"];
        if names.iter().any(|name| changes.contains_key(OsStr::new(name))) {
            if let Some(value) = names.into_iter().find_map(|name| lookup(&changes, name.as_ref()).filter(|v| !v.is_empty())) {
                return value.into();
            }
        }
    }
    std::env::temp_dir()
}

fn change(name: &OsStr, value: Option<&OsStr>) {
    let bytes = name.as_encoded_bytes();
    if bytes.is_empty() || bytes.contains(&b'=') || bytes.contains(&0) || value.is_some_and(|v| v.as_encoded_bytes().contains(&0)) {
        return;
    }
    CHANGES.write().insert(key(name).into_owned(), value.map(OsStr::to_owned));
}

pub(crate) fn set_var(name: impl AsRef<OsStr>, value: impl AsRef<OsStr>) {
    change(name.as_ref(), Some(value.as_ref()));
}

pub(crate) fn remove_var(name: impl AsRef<OsStr>) {
    change(name.as_ref(), None);
}

pub(crate) fn vars_os() -> impl Iterator<Item = (OsString, OsString)> {
    // Snapshot before returning: callers can themselves change the environment
    // during iteration. Preserve the order of existing keys.
    let mut changes = CHANGES.read().clone();
    let inherited = std::env::vars_os();
    let mut vars = Vec::with_capacity(inherited.size_hint().0 + changes.len());
    for (name, value) in inherited {
        match changes.remove(&*key(&name)) {
            Some(Some(replacement)) => vars.push((name, replacement)),
            Some(None) => (),
            None => vars.push((name, value)),
        }
    }
    vars.extend(changes.into_iter().filter_map(|(name, value)| Some((name, value?))));
    vars.into_iter()
}

pub(crate) fn vars() -> impl Iterator<Item = (String, String)> {
    vars_os().map(|(name, value)| (name.into_string().unwrap(), value.into_string().unwrap()))
}

/// Apply only the delta at construction. Explicit env, removals, and env_clear
/// (especially for sandboxed children) must always take precedence.
pub(crate) fn command(program: impl AsRef<OsStr>) -> Command {
    let mut command = Command::new(program);
    for (name, value) in CHANGES.read().iter() {
        match value {
            Some(value) => command.env(name, value),
            None => command.env_remove(name),
        };
    }
    command
}

// reqwest and raw hyper connections would otherwise keep reading the launch
// proxy even after the runner redirects traffic to its authorization listener.
struct Proxies {
    http: String,
    https: String,
    all: String,
    no: String,
}

fn proxies() -> Option<Proxies> {
    const NAMES: [&str; 9] = ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy", "REQUEST_METHOD"];
    let changes = CHANGES.read();
    if !NAMES.iter().any(|name| changes.contains_key(OsStr::new(name))) {
        return None;
    }
    let get = |name: &str| lookup(&changes, name.as_ref());
    // Match hyper-util's CGI guard and upper-case-first precedence.
    let cgi = get("REQUEST_METHOD").is_some();
    let first = |upper, lower| {
        if cgi { return String::new(); }
        [upper, lower].into_iter().find_map(|name| get(name)?.into_string().ok()).unwrap_or_default()
    };
    Some(Proxies {
        http: first("HTTP_PROXY", "http_proxy"),
        https: first("HTTPS_PROXY", "https_proxy"),
        all: first("ALL_PROXY", "all_proxy"),
        no: first("NO_PROXY", "no_proxy"),
    })
}

pub(crate) fn proxy_matcher() -> hyper_util::client::proxy::matcher::Matcher {
    use hyper_util::client::proxy::matcher::Matcher;
    match proxies() {
        Some(p) => Matcher::builder().http(p.http).https(p.https).all(p.all).no(p.no).build(),
        None => Matcher::from_system(),
    }
}

pub(crate) fn http_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder();
    let Some(p) = proxies() else { return builder };
    let mut builder = builder.no_proxy();
    for proxy in [reqwest::Proxy::http(p.http), reqwest::Proxy::https(p.https), reqwest::Proxy::all(p.all)].into_iter().flatten() {
        builder = builder.proxy(proxy.no_proxy(reqwest::NoProxy::from_string(&p.no)));
    }
    builder
}

/// Runs `test` (its full path) again in a process of its own and returns true
/// only there, so that the caller runs its body where no other test has changed
/// the session environment. The process does not inherit the variables of a
/// Claude Code session that started the test run.
#[cfg(test)]
pub(crate) fn alone(test: &str) -> bool {
    const MARKER: &str = "MIKMIK_TEST_ALONE";
    const SESSION: [&str; 4] = ["CLAUDECODE", "CLAUDE_CODE_", "ENABLE_PROMPT_CACHING", "FORCE_PROMPT_CACHING"];
    if std::env::var(MARKER).is_ok_and(|name| name == test) {
        return true;
    }
    let mut child = Command::new(std::env::current_exe().unwrap());
    child.args(["--exact", test]).env(MARKER, test);
    for (name, _) in std::env::vars_os() {
        if SESSION.iter().any(|prefix| name.to_string_lossy().starts_with(prefix)) {
            child.env_remove(name);
        }
    }
    let output = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    // A misspelled path runs no test and still exits with success.
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_changes_are_visible_across_threads_but_only_inherited_by_selected_children() {
        const TEST: &str = "runtime_env::tests::runtime_changes_are_visible_across_threads_but_only_inherited_by_selected_children";
        const ORIGINAL: &str = "MIKMIK_TEST_ORIGINAL";
        const ADDED: &str = "MIKMIK_TEST_ADDED";
        let exe = std::env::current_exe().unwrap();
        let run = |mut child: Command, stage: &str| {
            assert!(child.args(["--exact", TEST]).env("MIKMIK_ENV_STAGE", stage).status().unwrap().success());
        };
        match std::env::var("MIKMIK_ENV_STAGE").as_deref() {
            Ok("parent") => {
                let mut before = vars_os();
                std::thread::spawn(|| {
                    set_var(ADDED, "session");
                    remove_var(ORIGINAL);
                }).join().unwrap();
                assert!(before.any(|(k, v)| k == ORIGINAL && v == "launch"));
                assert_eq!(var(ADDED).as_deref(), Ok("session"));
                assert_eq!(var(ORIGINAL), Err(VarError::NotPresent));
                assert!(!vars_os().any(|(k, _)| k == ORIGINAL));
                assert_eq!(std::env::var(ORIGINAL).as_deref(), Ok("launch"));
                assert!(std::env::var_os(ADDED).is_none());
                run(crate::platform::command(&exe), "inherit");
                let mut overridden = crate::platform::command_async(&exe).into_std();
                overridden.env(ADDED, "explicit");
                run(overridden, "override");
                let mut cleared = command(&exe);
                cleared.env_clear();
                run(cleared, "clear");

                remove_var("REQUEST_METHOD");
                set_var("HTTPS_PROXY", "http://127.0.0.1:8777");
                set_var("NO_PROXY", "internal.example");
                let matcher = proxy_matcher();
                let proxied = matcher.intercept(&"https://external.example".parse().unwrap()).unwrap();
                assert_eq!(proxied.uri().port_u16(), Some(8777));
                assert!(matcher.intercept(&"https://internal.example".parse().unwrap()).is_none());
            }
            Ok(stage) => {
                assert!(std::env::var_os(ORIGINAL).is_none());
                let expected = match stage { "inherit" => Some("session"), "override" => Some("explicit"), "clear" => None, _ => panic!("unexpected stage") };
                assert_eq!(std::env::var(ADDED).ok().as_deref(), expected);
            }
            Err(_) => {
                let mut child = Command::new(exe);
                child.env(ORIGINAL, "launch").env_remove(ADDED);
                run(child, "parent");
            }
        }
    }
}
