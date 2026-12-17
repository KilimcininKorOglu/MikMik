use crate::util::ValueExt;
use crate::platform::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::handler;
use crate::permissions::Verdict;
use crate::sdk_control::{ControlError, Ctx, HandlerResult, Mode, Registration, Reply, Request};
use crate::tools::Runtime;

const DEFAULT_MAX_BYTES: u64 = 1_000_000;
const MAX_BYTES_CAP: u64 = 10_000_000;

pub fn handlers() -> Vec<Registration> {
    vec![
        ("file_suggestions", handler!(file_suggestions), Mode::Ordered),
        ("read_file", handler!(read_file), Mode::DetachedIf(read_file_detached)),
        ("get_workspace_diff", handler!(get_workspace_diff), Mode::Detached),
        ("get_plan", handler!(get_plan), Mode::Ordered),
        ("stage_file", handler!(stage_file), Mode::Detached),
        ("register_repo_root", handler!(register_repo_root), Mode::Detached),
        ("add_directory", handler!(add_directory), Mode::Detached),
        ("remove_directory", handler!(remove_directory), Mode::Detached),
    ]
}

async fn file_suggestions(ctx: Ctx, request: Request) -> HandlerResult {
    let cwd = ctx.rt.cwd();
    let additional = additional_dirs(&ctx.rt);
    let query = request.str_at("query").map(str::to_string);
    let found = tokio::task::spawn_blocking({
        let cwd = cwd.clone();
        move || match query {
            Some(query) => crate::tui::at_menu::file_index::suggestions(&query, true, &cwd, &additional),
            None => Vec::new(),
        }
    })
    .await
    .map_err(|_| ControlError::new("file_suggestions failed"))?;
    let suggestions: Vec<Value> = found.into_iter().map(|(path, _)| json!({ "path": path })).collect();
    Ok(Reply::body(json!({ "suggestions": suggestions, "cwd": cwd.display().to_string() })))
}

fn additional_dirs(rt: &Runtime) -> Vec<PathBuf> {
    rt.policy.lock().map(|policy| policy.additional_dirs.clone()).unwrap_or_default()
}

fn read_file_detached(request: &Request) -> bool {
    request.contains_key("anchor")
}

fn read_denied(path: &str) -> ControlError {
    ControlError::new(format!("read denied: {path}"))
}

fn expand(path: &str, cwd: &Path) -> PathBuf {
    let home = || crate::platform::home_dir().unwrap_or_default();
    let joined = if path == "~" {
        home()
    } else if let Some(rest) = path.strip_prefix("~/") {
        home().join(rest)
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        cwd.join(path)
    };
    crate::tools::normalize(&joined)
}

async fn read_file(ctx: Ctx, request: Request) -> HandlerResult {
    let path = request.str_at("path").unwrap_or_default().to_string();
    let rt = ctx.rt.clone();
    let reply = tokio::task::spawn_blocking(move || read_file_now(&rt, &path, &request))
        .await
        .map_err(|_| ControlError::new("read_file failed"))??;
    Ok(Reply::body(reply))
}

fn read_file_now(rt: &Runtime, requested: &str, request: &Request) -> Result<Value, ControlError> {
    use std::io::{Read, Seek, SeekFrom};

    let denied = || read_denied(requested);
    let max = match request.f64_at("max_bytes") {
        Some(n) if n > 0.0 => (n as u64).min(MAX_BYTES_CAP),
        _ => DEFAULT_MAX_BYTES,
    };
    let encoding_base64 = request.str_at("encoding") == Some("base64");
    let offset = match request.get("offset") {
        None => None,
        Some(Value::Number(n)) => match n.as_i64() {
            Some(value) if value.unsigned_abs() <= (1u64 << 53) - 1 => Some(value),
            _ => return Err(denied()),
        },
        Some(_) => return Err(denied()),
    };
    if let Some(anchor) = request.get("anchor") {
        // As-written lookups walk files the session holds; no anchor root is
        // resolved for this session, so the read is refused as unserved.
        if anchor.str_at("kind") == Some("as_written") {
            return Err(ControlError::coded(format!("read denied: {requested}"), "read_denied"));
        }
        return Err(denied());
    }
    let cwd = rt.cwd();
    let absolute = expand(requested, &cwd);
    if requested.is_empty() {
        return Err(denied());
    }
    let allowed = rt
        .policy
        .lock()
        .map(|policy| {
            let target = crate::platform::canonicalize(&absolute).unwrap_or_else(|_| absolute.clone());
            let input = json!({ "file_path": target.display().to_string() });
            matches!(policy.judge_at(&cwd, "Read", &input), Verdict::Allow(_))
        })
        .unwrap_or(false);
    if !allowed {
        return Err(denied());
    }
    let mut file = std::fs::File::open(&absolute).map_err(|_| denied())?;
    let meta = crate::platform::fstat(&file).map_err(|_| denied())?;
    if !meta.is_file() {
        return Err(denied());
    }
    let size = meta.len();
    let start = match offset {
        Some(value) if value < 0 => size.saturating_sub(value.unsigned_abs()),
        Some(value) => (value as u64).min(size),
        None => 0,
    };
    let available = size - start;
    let take = available.min(max);
    file.seek(SeekFrom::Start(start)).map_err(|_| denied())?;
    let mut bytes = Vec::with_capacity(take as usize);
    file.take(take).read_to_end(&mut bytes).map_err(|_| denied())?;
    let truncated = available > max;

    let mut out = Map::new();
    if encoding_base64 {
        use base64::Engine;
        out.insert("contents".into(), json!(base64::engine::general_purpose::STANDARD.encode(&bytes)));
    } else {
        out.insert("contents".into(), json!(String::from_utf8_lossy(&bytes)));
    }
    out.insert("absPath".into(), json!(absolute.display().to_string()));
    if truncated {
        out.insert("truncated".into(), json!(true));
    }
    if encoding_base64 {
        out.insert("encoding".into(), json!("base64"));
    } else {
        out.insert("lossy".into(), json!(std::str::from_utf8(&bytes).is_err()));
    }
    if offset.is_some() {
        let stamp = format!("{}:{}:{}:{}:{}", meta.dev(), meta.ino(), size, nanos(meta.mtime(), meta.mtime_nsec()), nanos(meta.ctime(), meta.ctime_nsec()));
        out.insert("offset".into(), json!(start));
        out.insert("read_bytes".into(), json!(bytes.len()));
        out.insert("total_bytes".into(), json!(size));
        out.insert("etag".into(), json!(format!("{:x}", Sha256::digest(stamp.as_bytes()))));
    }
    out.insert("requested_path".into(), json!(requested));
    Ok(Value::Object(out))
}

fn nanos(secs: i64, nsec: i64) -> i128 {
    i128::from(secs) * 1_000_000_000 + i128::from(nsec)
}

async fn get_workspace_diff(ctx: Ctx, request: Request) -> HandlerResult {
    if request.bool_at("liveReply") == Some(true) {
        return Err(ControlError::coded("Unsupported control request subtype: get_workspace_diff with this liveReply", "unsupported_request"));
    }
    let cwd = ctx.rt.cwd();
    let started = ctx
        .rt
        .session
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().map(|session| session.record.started_ms as f64))
        .unwrap_or(0.0);
    let response = tokio::task::spawn_blocking(move || workspace_diff(&cwd, started))
        .await
        .map_err(|_| ControlError::new("get_workspace_diff failed"))?;
    Ok(Reply::body(response))
}

fn workspace_diff(cwd: &Path, session_start_ms: f64) -> Value {
    use crate::diff_panel::{DiffSource, Mode as DiffMode, Outcome};
    let source = match DiffSource::resolve(cwd) {
        Ok(Some(source)) => source,
        Ok(None) => return json!({ "diff": null, "noDiffReason": "no-repository" }),
        Err(()) => return json!({ "diff": null, "noDiffReason": "git-unavailable" }),
    };
    let data = match source.fetch_diff(DiffMode::Uncommitted, session_start_ms) {
        Outcome::Data(data) => data,
        Outcome::NoRepository => return json!({ "diff": null, "noDiffReason": "no-repository" }),
        Outcome::Unavailable => return json!({ "diff": null, "noDiffReason": "git-unavailable" }),
    };
    let bodies = source.fetch_hunks(&data, &data.files);
    let mut per_file = Vec::new();
    let mut hunks = Vec::new();
    let mut line_capped = Vec::new();
    let mut skipped_large = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for file in &data.files {
        let entry = diff_row(file, !seen.insert(file.path.as_str()));
        per_file.push(Value::Object(entry));
        if let Some(Some(body)) = bodies.get(&file.path) {
            if body.is_large {
                skipped_large.push(json!(file.path));
            }
            if body.is_truncated {
                line_capped.push(json!(file.path));
            }
            if !body.hunks.is_empty() {
                let list: Vec<Value> = body
                    .hunks
                    .iter()
                    .map(|hunk| {
                        let old = hunk.lines.iter().filter(|line| line.starts_with(' ') || line.starts_with('-')).count();
                        let new = hunk.lines.iter().filter(|line| line.starts_with(' ') || line.starts_with('+')).count();
                        json!({ "oldStart": hunk.old_start, "oldLines": old, "newStart": hunk.new_start, "newLines": new, "lines": hunk.lines })
                    })
                    .collect();
                hunks.push(json!({ "path": file.path, "hunks": list }));
            }
        }
    }
    let digest = Sha256::digest(data.repository.toplevel.as_bytes());
    let root_id = {
        use base64::Engine;
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&digest[..16])
    };
    json!({
        "diff": {
            "stats": {
                "filesCount": data.stats.files_count,
                "linesAdded": data.stats.lines_added,
                "linesRemoved": data.stats.lines_removed,
            },
            "perFileStats": per_file,
            "omitted": { "files": 0, "exact": true },
            "hunks": hunks,
            "lineCapped": line_capped,
            "skippedLarge": skipped_large,
            "restricted": [],
            "source": { "kind": "working-tree" },
            "rootId": root_id,
        }
    })
}

fn diff_row(file: &crate::diff_panel::FileStat, repeated: bool) -> Map<String, Value> {
    let shown = git_quoted(&file.path);
    let path = match &file.renamed_from {
        Some(from) => rename_form(&git_quoted(from), &shown),
        None => shown.clone(),
    };
    let mut entry = Map::new();
    entry.insert("path".into(), json!(path));
    entry.insert("added".into(), json!(file.added));
    entry.insert("removed".into(), json!(file.removed));
    entry.insert("isBinary".into(), json!(file.is_binary));
    entry.insert("isUntracked".into(), json!(file.is_untracked));
    if let Some(status) = file.status {
        entry.insert("status".into(), json!(status));
        let new_path = plain_path(&file.path);
        if !repeated {
            match (&file.renamed_from, new_path) {
                (Some(from), Some(new_path)) => {
                    if let Some(previous) = plain_path(from) {
                        entry.insert("previousPath".into(), json!(previous));
                        entry.insert("newPath".into(), json!(new_path));
                    }
                }
                (None, Some(new_path)) if shown != file.path => {
                    entry.insert("newPath".into(), json!(new_path));
                }
                _ => {}
            }
        }
        entry.insert("uncommittedStatus".into(), json!(status));
    }
    entry
}

fn git_quoted(name: &str) -> String {
    if !name.bytes().any(|byte| byte < 0x20 || byte == b'"' || byte == b'\\' || byte >= 0x7f) {
        return name.to_string();
    }
    let mut out = String::from("\"");
    for byte in name.bytes() {
        match byte {
            0x07 => out.push_str("\\a"),
            0x08 => out.push_str("\\b"),
            b'\t' => out.push_str("\\t"),
            b'\n' => out.push_str("\\n"),
            0x0b => out.push_str("\\v"),
            0x0c => out.push_str("\\f"),
            b'\r' => out.push_str("\\r"),
            b'"' => out.push_str("\\\""),
            b'\\' => out.push_str("\\\\"),
            byte if byte < 0x20 || byte >= 0x7f => out.push_str(&format!("\\{byte:03o}")),
            byte => out.push(byte as char),
        }
    }
    out.push('"');
    out
}

fn rename_form(old: &str, new: &str) -> String {
    if old.starts_with('"') || new.starts_with('"') {
        return format!("{old} => {new}");
    }
    let (a, b) = (old.as_bytes(), new.as_bytes());
    let mut prefix = 0;
    let mut index = 0;
    while index < a.len() && index < b.len() && a[index] == b[index] {
        if a[index] == b'/' {
            prefix = index + 1;
        }
        index += 1;
    }
    let floor = prefix.saturating_sub(1);
    let mut suffix = 0;
    let (mut i, mut j) = (a.len() as isize - 1, b.len() as isize - 1);
    while i >= floor as isize && j >= floor as isize && a[i as usize] == b[j as usize] {
        if a[i as usize] == b'/' {
            suffix = a.len() - i as usize;
        }
        i -= 1;
        j -= 1;
    }
    if prefix + suffix == 0 {
        return format!("{old} => {new}");
    }
    let lead = &old[..prefix];
    let tail = &old[old.len() - suffix..];
    let old_mid = &old[prefix..prefix.max(old.len() - suffix)];
    let new_mid = &new[prefix..prefix.max(new.len() - suffix)];
    format!("{lead}{{{old_mid} => {new_mid}}}{tail}")
}

static REFUSED_IN_PATH: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(concat!(
        r"[\p{Cc}\p{Cf}\p{Co}\p{Cn}\x{2028}\x{2029}\x{ad}\x{34f}\x{61c}\x{115f}-\x{1160}\x{17b4}-\x{17b5}",
        r"\x{180b}-\x{180f}\x{200b}-\x{200f}\x{202a}-\x{202e}\x{2060}-\x{206f}\x{3164}\x{fe00}-\x{fe0f}\x{feff}",
        r"\x{ffa0}\x{fff0}-\x{fffb}\x{1107f}\x{13430}-\x{1343f}\x{16fe4}\x{1bca0}-\x{1bca3}\x{1d173}-\x{1d17a}",
        r"\x{e0000}-\x{e0fff}\x{2800}\x{fffd}]|[^\x{20}\P{Zs}]",
    ))
    .expect("valid pattern")
});

fn plain_path(name: &str) -> Option<&str> {
    let other_path = name.contains('\\')
        || name.contains(" => ")
        || name.starts_with('/')
        || name.as_bytes().get(1) == Some(&b':') && name.as_bytes()[0].is_ascii_alphabetic()
        || name.split('/').any(|part| dots_part(part) == "..");
    (!other_path && !REFUSED_IN_PATH.is_match(name)).then_some(name)
}

fn dots_part(part: &str) -> &str {
    let mut end = part.len();
    loop {
        let trimmed = part[..end].trim_end_matches(' ');
        if trimmed == "." || trimmed == ".." {
            return trimmed;
        }
        let undotted = trimmed.trim_end_matches('.');
        if undotted.len() == end {
            return trimmed;
        }
        end = undotted.len();
    }
}

async fn get_plan(ctx: Ctx, _request: Request) -> HandlerResult {
    let path = ctx.rt.policy.lock().ok().and_then(|policy| policy.plan_file.clone());
    let content = path.as_ref().and_then(|path| std::fs::read_to_string(path).ok());
    match (path, content) {
        (Some(path), Some(content)) => Ok(Reply::body(json!({ "exists": true, "content": content, "path": path.display().to_string() }))),
        _ => Ok(Reply::body(json!({ "exists": false }))),
    }
}

const MOUNT_REFUSAL: &str = "mount_path must be under /uploads/ or /outputs/, under /connector-downloads/ or /desktop-browser-downloads/ on a managed remote session, or under /browser-downloads/ in a tool container";

fn mount_dest(request: &Request) -> Result<String, ControlError> {
    match request.get("mount_path") {
        Some(Value::String(path)) => {
            if path.starts_with("/uploads/") || path.starts_with("/outputs/") {
                Ok(path.clone())
            } else {
                Err(ControlError::new(MOUNT_REFUSAL))
            }
        }
        other => Err(ControlError::new(format!(
            "{} is not an object (evaluating 'e.includes')",
            match other {
                None => "undefined".to_string(),
                Some(Value::Null) => "null".to_string(),
                Some(value) => value.to_string(),
            }
        ))),
    }
}

async fn stage_file(_ctx: Ctx, _request: Request) -> HandlerResult {
    if crate::runtime_env::var_os("CLAUDE_CODE_REMOTE_SESSION_ID").is_none() {
        return Err(ControlError::new("CLAUDE_CODE_REMOTE_SESSION_ID unset"));
    }
    Err(ControlError::new("stage_file is available only inside a managed remote container"))
}

async fn add_directory(_ctx: Ctx, request: Request) -> HandlerResult {
    let dest = mount_dest(&request)?;
    if !dest.starts_with("/uploads/") {
        return Err(ControlError::new("add_directory mount_path must be under /uploads/"));
    }
    let env_on = crate::runtime_env::var("CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD").is_ok_and(|value| !matches!(value.as_str(), "" | "0" | "false"));
    if !env_on {
        return Err(ControlError::new(
            "add_directory requires CLAUDE_CODE_ADDITIONAL_DIRECTORIES_CLAUDE_MD to be set in the container environment",
        ));
    }
    if crate::runtime_env::var_os("CLAUDE_CODE_REMOTE_SESSION_ID").is_none() {
        return Err(ControlError::new("CLAUDE_CODE_REMOTE_SESSION_ID unset"));
    }
    Err(ControlError::new("add_directory is available only inside a managed remote container"))
}

async fn remove_directory(ctx: Ctx, request: Request) -> HandlerResult {
    let dest = mount_dest(&request)?;
    let folder = Path::new(&dest).parent().map(Path::to_path_buf).unwrap_or_default();
    let removed = {
        let mut policy = ctx.rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        let before = policy.additional_dirs.len();
        policy.additional_dirs.retain(|dir| dir != &folder);
        policy.host_directory_sources.remove(&folder);
        policy.additional_dirs.len() != before
    };
    if removed {
        let all = additional_dirs(&ctx.rt);
        crate::agent::announce_directories(&ctx.rt, &[], &[folder], &all);
    }
    Ok(Reply::body(json!({})))
}

async fn register_repo_root(ctx: Ctx, request: Request) -> HandlerResult {
    let directory = request.str_at("directory").map(str::to_string);
    let rt = ctx.rt.clone();
    let resolved = register_scope(&rt, directory.as_deref())?;
    let all = {
        let mut policy = rt.policy.lock().unwrap_or_else(|error| error.into_inner());
        policy.additional_dirs.push(resolved.clone());
        policy.additional_dirs.clone()
    };
    crate::agent::announce_directories(&rt, std::slice::from_ref(&resolved), &[], &all);
    if let Some(text) = directory.as_deref().and_then(|given| crate::config::add_dir_plugins::attached_mid_session(&resolved, given)) {
        informational_notice(&ctx, &text);
    }
    directory_added_hook(rt, resolved.display().to_string());
    Ok(Reply::body(json!({ "directory": resolved.display().to_string() })))
}

fn informational_notice(ctx: &Ctx, text: &str) {
    let row = ctx.rt.session.lock().ok().and_then(|mut guard| {
        guard.as_mut().map(|session| {
            session.record_system(
                vec![("subtype", json!("informational")), ("content", json!(text)), ("isMeta", json!(false))],
                vec![("level", json!("notice"))],
            )
        })
    });
    let uuid = row.as_ref().map_or(Value::Null, |row| row["uuid"].clone());
    ctx.emit(&json!({
        "type": "system",
        "subtype": "informational",
        "content": text,
        "level": "notice",
        "uuid": uuid,
        "session_id": ctx.rt.current_conversation_id().unwrap_or_default(),
    }));
}

fn register_scope(rt: &Runtime, directory: Option<&str>) -> Result<PathBuf, ControlError> {
    let unresolved = || ControlError::new("register_repo_root: target path could not be resolved");
    let given = directory.ok_or_else(unresolved)?;
    let cwd = rt.cwd();
    let resolved = crate::platform::canonicalize(expand(given, &cwd)).map_err(|_| unresolved())?;
    if !resolved.is_dir() {
        return Err(unresolved());
    }
    let root = crate::platform::canonicalize(&cwd).unwrap_or(cwd);
    if resolved == root {
        return Err(ControlError::new(format!(
            "register_repo_root: {given} is the session's working directory, which is already registered; pass the cloned repo's own directory instead"
        )));
    }
    let launch_roots: Vec<PathBuf> = rt.additional_dirs.iter().filter_map(|dir| crate::platform::canonicalize(dir).ok()).collect();
    if !resolved.starts_with(&root) && !launch_roots.iter().any(|dir| resolved.starts_with(dir)) {
        return Err(ControlError::new(format!(
            "register_repo_root: {given} is not a subdirectory of the session's working directory or of a launch-time --add-dir root that still leads where it first did"
        )));
    }
    let registered = additional_dirs(rt).iter().any(|dir| crate::platform::canonicalize(dir).unwrap_or_else(|_| dir.clone()) == resolved);
    if registered {
        return Err(ControlError::new(format!("register_repo_root: {given} is already a registered working directory")));
    }
    Ok(resolved)
}

fn directory_added_hook(rt: Arc<Runtime>, directory: String) {
    let mut payload = crate::agent::hook_payload(
        &rt,
        "DirectoryAdded",
        None,
        None,
        vec![("directory", json!(directory)), ("source", json!("register_repo_root"))],
    );
    if let Value::Object(map) = &mut payload {
        map.shift_remove("permission_mode");
    }
    tokio::spawn(async move {
        let run = rt.hooks.run_event(crate::hooks::HookEvent::DirectoryAdded, None, "", &payload).await;
        for result in run.results.iter() {
            if let Some(message) = result.system_message.as_deref().filter(|message| !message.is_empty()) {
                crate::skills::debug_log_line(&format!("DirectoryAdded hook: {message}"));
            }
            if !result.succeeded && !result.output.is_empty() {
                crate::skills::debug_log_line(&format!("DirectoryAdded hook failed: {}", result.output));
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff_panel::FileStat;

    fn stat(path: &str, renamed_from: Option<&str>, status: Option<&'static str>, untracked: bool) -> FileStat {
        FileStat {
            path: path.into(),
            renamed_from: renamed_from.map(str::to_string),
            added: 1,
            removed: 0,
            is_binary: false,
            is_untracked: untracked,
            is_pre_session: false,
            status,
        }
    }

    #[test]
    fn renamed_rows_name_both_paths_in_git_rename_form() {
        let row = diff_row(&stat("dir/new.txt", Some("dir/old.txt"), Some("renamed"), false), false);
        assert_eq!(row["path"], "dir/{old.txt => new.txt}");
        assert_eq!(row["status"], "renamed");
        assert_eq!(row["previousPath"], "dir/old.txt");
        assert_eq!(row["newPath"], "dir/new.txt");
        assert_eq!(row["uncommittedStatus"], "renamed");
        assert!(row.get("renamedFrom").is_none());
        assert_eq!(rename_form("a/b/c.txt", "a/d/c.txt"), "a/{b => d}/c.txt");
        assert_eq!(rename_form("x.txt", "y.txt"), "x.txt => y.txt");
    }

    #[test]
    fn unsafe_or_quoted_names_follow_the_display_rules() {
        let row = diff_row(&stat("b => c", Some("a"), Some("renamed"), false), false);
        assert!(row.get("previousPath").is_none() && row.get("newPath").is_none());
        let row = diff_row(&stat("evil\u{202e}txt", None, Some("modified"), false), false);
        assert_eq!(row["path"], "\"evil\\342\\200\\256txt\"");
        assert!(row.get("newPath").is_none());
        let row = diff_row(&stat("caf\u{e9}.txt", None, Some("added"), true), false);
        assert_eq!(row["path"], "\"caf\\303\\251.txt\"");
        assert_eq!(row["newPath"], "caf\u{e9}.txt");
        assert_eq!(row["status"], "added");
        let row = diff_row(&stat("gone.txt", None, Some("removed"), false), false);
        assert_eq!(row["status"], "removed");
        assert!(row.get("newPath").is_none());
        assert_eq!(plain_path("a/.. ./b"), None);
        assert_eq!(plain_path("C:x"), None);
        assert_eq!(plain_path("a/b.txt"), Some("a/b.txt"));
    }
}
