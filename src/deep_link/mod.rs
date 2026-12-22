mod link;
mod register;
mod terminal;
#[cfg(target_os = "macos")]
mod url_event;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

pub(crate) use register::register_once;

pub(crate) const SCHEME: &str = "claude-cli";
pub(crate) const HANDLER_BUNDLE_ID: &str = "com.anthropic.claude-code-url-handler";

const INJECTED_ARGUMENTS: &str = "mikmik: rejected deep-link invocation \u{2014} unexpected arguments after the URI.\nThe OS protocol handler passes exactly `--handle-uri <uri>`; extra arguments indicate argument injection via the URL. If invoking --handle-uri manually, place other flags before it.";

pub(crate) fn process_entry(argv: &[String]) -> Option<i32> {
    if let Some(at) = argv.iter().position(|arg| arg == "--handle-uri") {
        if let Some(uri) = argv.get(at + 1).filter(|uri| !uri.is_empty()) {
            if argv.len() > at + 2 {
                eprintln!("{INJECTED_ARGUMENTS}");
                return Some(1);
            }
            return Some(terminal::handle_uri(uri));
        }
    }
    if crate::runtime_env::var("__CFBundleIdentifier").as_deref() == Ok(HANDLER_BUNDLE_ID) {
        return Some(url_scheme_launch());
    }
    None
}

#[cfg(target_os = "macos")]
fn url_scheme_launch() -> i32 {
    url_event::wait_for_url(std::time::Duration::from_secs(5)).map_or(1, |uri| terminal::handle_uri(&uri))
}

#[cfg(not(target_os = "macos"))]
fn url_scheme_launch() -> i32 {
    1
}

pub(crate) struct LaunchPrompt {
    pub(crate) from_link: bool,
    pub(crate) length: usize,
    pub(crate) text: Option<String>,
}

static LAUNCH_PROMPT: OnceLock<LaunchPrompt> = OnceLock::new();

pub(crate) fn launch_prompt() -> Option<&'static LaunchPrompt> {
    LAUNCH_PROMPT.get()
}

pub(crate) struct LaunchFlags<'a> {
    pub(crate) origin: bool,
    pub(crate) prefill_b64: Option<&'a str>,
    pub(crate) cwd_b64: Option<&'a str>,
    pub(crate) repo: Option<&'a str>,
    pub(crate) last_fetch: Option<&'a str>,
}

fn decode_b64url(text: &str) -> String {
    let mut sextets = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        sextets.push(value);
    }
    let mut bytes = Vec::with_capacity(sextets.len() * 3 / 4);
    for chunk in sextets.chunks(4) {
        let joined = chunk.iter().enumerate().fold(0u32, |acc, (index, value)| acc | (u32::from(*value) << (18 - 6 * index)));
        let whole = match chunk.len() {
            4 => 3,
            3 => 2,
            2 => 1,
            _ => 0,
        };
        bytes.extend(joined.to_be_bytes()[1..1 + whole].iter());
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

pub(crate) fn apply_launch_flags(prefill: &mut Option<String>, flags: &LaunchFlags) {
    if !flags.origin {
        return;
    }
    if let Some(encoded) = flags.prefill_b64.filter(|_| prefill.is_none()) {
        match link::sanitize_query(&decode_b64url(encoded)) {
            Ok(text) => *prefill = Some(text),
            Err(message) => crate::skills::debug_log_at("ERROR", &format!("Ignoring invalid --prefill-b64: {message}")),
        }
    }
    if let Some(encoded) = flags.cwd_b64 {
        let cwd = decode_b64url(encoded);
        let changed = link::check_cwd(&cwd).and_then(|()| std::env::set_current_dir(&cwd).map_err(|error| error.to_string()));
        match changed {
            Ok(()) => crate::skills::debug_log_line("deeplink: originalCwd changed"),
            Err(message) => crate::skills::debug_log_at("ERROR", &format!("Ignoring invalid --deep-link-cwd-b64: {message}")),
        }
    }
}

pub(crate) fn note_launch(prefill: Option<&str>, flags: &LaunchFlags) {
    let prefill = prefill.filter(|text| !text.is_empty());
    let length = prefill.map(|text| text.encode_utf16().count());
    if flags.origin {
        let cwd = std::env::current_dir().unwrap_or_default();
        let last_fetch = flags.last_fetch.and_then(|ms| ms.trim().parse::<f64>().ok()).filter(|ms| ms.is_finite());
        crate::skills::debug_log_at("INFO", &origin_note(&cwd, length, flags.repo, last_fetch));
    }
    if let (Some(length), Some(prompt)) = (length, prefill) {
        let text = flags.origin.then(|| prompt.to_string());
        let _ = LAUNCH_PROMPT.set(LaunchPrompt { from_link: flags.origin, length, text });
    }
}

const STALE_FETCH_MS: f64 = 604_800_000.0;
pub(crate) const LONG_PROMPT: usize = 1000;

fn origin_note(cwd: &Path, prefill_length: Option<usize>, repo: Option<&str>, last_fetch: Option<f64>) -> String {
    let home = crate::platform::home_dir().unwrap_or_default();
    let shown = match cwd.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => cwd.display().to_string(),
    };
    let mut lines = vec![format!("This session was opened by an external deep link in {shown}")];
    if let Some(repo) = repo.filter(|repo| !repo.is_empty()) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_millis() as f64);
        let when = last_fetch
            .and_then(|ms| chrono::DateTime::from_timestamp_millis(ms as i64))
            .map_or_else(|| "never".to_string(), |at| at.to_rfc3339());
        let stale = last_fetch.is_none_or(|ms| now - ms > STALE_FETCH_MS);
        let suffix = if stale { " \u{2014} CLAUDE.md may be stale" } else { "" };
        lines.push(format!("Resolved {repo} from local clones \u{b7} last fetched {when}{suffix}"));
    }
    if let Some(length) = prefill_length.filter(|length| *length > 0) {
        lines.push(if length > LONG_PROMPT {
            format!("The prompt below ({length} chars) was supplied by the link \u{2014} scroll to review the entire prompt before pressing Enter.")
        } else {
            "The prompt below was supplied by the link \u{2014} review carefully before pressing Enter.".to_string()
        });
    }
    lines.join("\n")
}

fn git_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|meta| meta.is_dir() || meta.is_file()))
        .map(Path::to_path_buf)
}

fn git_dir(cwd: &Path) -> Option<PathBuf> {
    let root = git_root(cwd)?;
    let dot_git = root.join(".git");
    if std::fs::metadata(&dot_git).ok()?.is_file() {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let target = text.trim().strip_prefix("gitdir:")?.trim().to_string();
        return Some(root.join(target));
    }
    Some(dot_git)
}

pub(crate) fn track_repo_path(cwd: &Path) {
    let cwd = cwd.to_path_buf();
    std::thread::spawn(move || {
        let Some(repo) = crate::cloud::current_repo(&cwd) else {
            crate::skills::debug_log_line("Not in a GitHub repository, skipping path mapping update");
            return;
        };
        let root = git_root(&cwd).unwrap_or(cwd);
        let path = crate::platform::canonicalize(&root)
            .map(|real| crate::unicode_norm::nfc(&real.to_string_lossy()))
            .unwrap_or_else(|_| root.to_string_lossy().into_owned());
        let key = repo.to_lowercase();
        let known: Vec<String> = crate::config::read_global_root()
            .pointer(&format!("/githubRepoPaths/{}", key.replace('~', "~0").replace('/', "~1")))
            .and_then(serde_json::Value::as_array)
            .map(|paths| paths.iter().filter_map(|path| path.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        if known.first() == Some(&path) {
            crate::skills::debug_log_line(&format!("Path {path} already tracked for repo {key}"));
            return;
        }
        let written = crate::config::transact_global(|root| {
            let object = root.as_object_mut().ok_or_else(|| anyhow::anyhow!("global config is not an object"))?;
            let mut paths = match object.get("githubRepoPaths") {
                Some(serde_json::Value::Object(paths)) => paths.clone(),
                _ => serde_json::Map::new(),
            };
            let current: Vec<serde_json::Value> = paths
                .get(&key)
                .and_then(serde_json::Value::as_array)
                .map(|list| list.iter().filter(|entry| entry.as_str() != Some(path.as_str())).cloned().collect())
                .unwrap_or_default();
            let mut list = vec![serde_json::Value::String(path.clone())];
            list.extend(current);
            paths.insert(key.clone(), serde_json::Value::Array(list));
            object.insert("githubRepoPaths".into(), serde_json::Value::Object(paths));
            Ok(())
        });
        match written {
            Ok(()) => crate::skills::debug_log_line(&format!("Added {path} to tracked paths for repo {key}")),
            Err(error) => crate::skills::debug_log_line(&format!("Error updating repo path mapping: {error}")),
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64url_decodes_both_alphabets_and_stops_at_padding() {
        assert_eq!(decode_b64url("Zml4IGl0"), "fix it");
        assert_eq!(decode_b64url("L3RtcC93"), "/tmp/w");
        assert_eq!(decode_b64url("Pz8_"), "???");
        assert_eq!(decode_b64url("Pz8/"), "???");
        assert_eq!(decode_b64url("YQ==Zm9v"), "a");
    }

    #[test]
    fn a_deep_link_prompt_needs_the_origin_flag() {
        let mut prefill = None;
        let flags = LaunchFlags { origin: false, prefill_b64: Some("Zml4IGl0"), cwd_b64: None, repo: None, last_fetch: None };
        apply_launch_flags(&mut prefill, &flags);
        assert_eq!(prefill, None);
        let flags = LaunchFlags { origin: true, ..flags };
        apply_launch_flags(&mut prefill, &flags);
        assert_eq!(prefill.as_deref(), Some("fix it"));
        let mut typed = Some("typed".to_string());
        apply_launch_flags(&mut typed, &flags);
        assert_eq!(typed.as_deref(), Some("typed"));
    }
}
