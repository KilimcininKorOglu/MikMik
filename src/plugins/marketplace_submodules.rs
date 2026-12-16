use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::git_env;

const PATHSPEC_CHARS: usize = 24_000;
const MAX_PATHS: usize = 10_000;
const GREP_LIMIT: Duration = Duration::from_millis(10_000);
const MANIFEST_CAP: u64 = 5_242_880;
const FILE_CAP: u64 = 1_048_576;
const MANIFEST: &str = ".claude-plugin/marketplace.json";
const ROOT_MANIFESTS: [&str; 2] = [".claude-plugin/plugin.json", "plugin.json"];
const ROOT_FILES: [&str; 4] = [".mcp.json", ".lsp.json", "hooks/hooks.json", "monitors/monitors.json"];
const ROOT_FOLDERS: [&str; 10] = ["commands", "skills", "agents", "hooks", "themes", "output-styles", "monitors", "workflows", "bin", "hljs"];
const LITERAL_PATHSPECS: [(&str, &str); 4] = [("GIT_LITERAL_PATHSPECS", "1"), ("GIT_GLOB_PATHSPECS", "0"), ("GIT_NOGLOB_PATHSPECS", "0"), ("GIT_ICASE_PATHSPECS", "0")];

pub(super) enum Fetched {
    Done,
    Failed(git_env::Run),
    Refused(String),
}

fn left(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1))
}

pub(super) fn fetch(dir: &Path, git: &git_env::PluginGit, deadline: Instant) -> Fetched {
    let declared = declared_paths(dir, git);
    if declared.as_ref().is_some_and(Vec::is_empty) {
        return Fetched::Done;
    }
    let recorded = declared.as_ref().and_then(|_| super::tracked(dir, git, "160000", None));
    let both: Option<Vec<String>> = match (&declared, &recorded) {
        (Some(declared), Some(recorded)) => {
            let recorded: HashSet<&String> = recorded.iter().collect();
            Some(declared.iter().filter(|path| recorded.contains(path)).cloned().collect())
        }
        _ => None,
    };
    let picked = match &both {
        None => None,
        Some(both) if both.is_empty() => Some(Vec::new()),
        Some(both) => needed(dir, both, git, deadline),
    };
    let picked = picked.filter(|paths| paths.join(" ").len() <= PATHSPEC_CHARS);
    crate::skills::debug_log_line(&format!(
        "Marketplace clone: {} submodules recorded, fetching {}",
        both.as_ref().map_or_else(|| "an unknown number of".to_string(), |both| both.len().to_string()),
        picked.as_ref().map_or_else(|| "all".to_string(), |paths| paths.len().to_string()),
    ));
    if picked.as_ref().is_some_and(Vec::is_empty) {
        return Fetched::Done;
    }
    let mut command = crate::platform::command("git");
    command.current_dir(dir).args(&git.in_checkout_args);
    if picked.is_none() {
        command.args(["-c", "submodule.active=."]);
    }
    command.args(["submodule", "update", "--init", "--recursive", "--depth", "1"]);
    if let Some(paths) = &picked {
        command.arg("--").args(paths);
    }
    git.env.apply(&mut command);
    for (name, value) in LITERAL_PATHSPECS {
        command.env(name, value);
    }
    crate::sandbox::helper_env::launch(&mut command);
    let run = match git_env::run_with_timeout(&mut command, Some(left(deadline))) {
        Ok(run) => run,
        Err(error) => {
            return Fetched::Failed(git_env::Run {
                output: std::process::Output { status: crate::platform::exit_status(1), stdout: Vec::new(), stderr: error.to_string().into_bytes() },
                timed_out: false,
            })
        }
    };
    if run.timed_out || !run.output.status.success() {
        return Fetched::Failed(run);
    }
    match super::submodule_refusal(dir, git) {
        Some(refusal) => Fetched::Refused(refusal),
        None => Fetched::Done,
    }
}

fn declared_paths(dir: &Path, git: &git_env::PluginGit) -> Option<Vec<String>> {
    let path = dir.join(".gitmodules");
    let text = match std::fs::symlink_metadata(&path) {
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Some(Vec::new()),
        Ok(meta) if meta.is_file() => std::fs::read(&path).ok()?,
        _ => return None,
    };
    let mut command = crate::platform::command("git");
    command
        .current_dir(dir)
        .args(&git.in_checkout_args)
        .args(["config", "--file", "-", "--no-includes", "-z", "--get-regexp", r"^submodule\..*\.path$"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    git.env.apply(&mut command);
    crate::sandbox::helper_env::launch(&mut command);
    let mut child = command.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let writer = std::thread::spawn(move || std::io::Write::write_all(&mut stdin, &text));
    let output = child.wait_with_output().ok()?;
    let _ = writer.join();
    match output.status.code() {
        Some(0) => {}
        Some(1) => return Some(Vec::new()),
        _ => return None,
    }
    let stdout = String::from_utf8(output.stdout).ok()?;
    let mut seen = HashSet::new();
    let mut paths = Vec::new();
    for entry in stdout.split('\0').filter(|entry| !entry.is_empty()) {
        let (_, value) = entry.split_once('\n')?;
        if seen.insert(value.to_string()) {
            paths.push(value.to_string());
        }
    }
    Some(paths)
}

fn needed(dir: &Path, submodules: &[String], git: &git_env::PluginGit, deadline: Instant) -> Option<Vec<String>> {
    let paths = match plugin_paths(dir) {
        Ok(paths) => paths?,
        Err(error) => {
            crate::skills::debug_log_at("WARN", &format!("Could not read the marketplace clone's plugin paths, fetching every submodule: {error}"));
            return None;
        }
    };
    let links = link_targets(dir, git)?;
    let mut wanted = paths.paths;
    wanted.extend(links);
    let chosen = under(submodules, &wanted);
    let Some(files) = paths.root_files else { return Some(chosen) };
    if chosen.len() == submodules.len() {
        return Some(chosen);
    }
    if !chosen.is_empty() {
        return None;
    }
    let timeout = left(deadline).min(GREP_LIMIT);
    match mentioned(dir, git, timeout, submodules, &files) {
        Some(false) => Some(Vec::new()),
        _ => None,
    }
}

fn under(submodules: &[String], paths: &[String]) -> Vec<String> {
    let prefixes: Vec<String> = paths.iter().map(|path| if path.is_empty() { String::new() } else { format!("{path}/") }).collect();
    submodules
        .iter()
        .filter(|submodule| {
            let own = format!("{}/", submodule.to_lowercase());
            prefixes.iter().any(|prefix| own.starts_with(prefix.as_str()) || prefix.starts_with(own.as_str()))
        })
        .cloned()
        .collect()
}

fn relative_key(path: &str) -> Option<String> {
    let path = path.replace('\\', "/");
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|last| *last != "..") => {
                parts.pop();
            }
            ".." if absolute => {}
            part => parts.push(part),
        }
    }
    let key = parts.join("/").to_lowercase();
    if key == ".." || key.starts_with("../") {
        return None;
    }
    Some(key)
}

struct PluginPaths {
    paths: Vec<String>,
    root_files: Option<Vec<String>>,
}

#[derive(Default)]
struct Keys {
    seen: HashSet<String>,
    order: Vec<String>,
}

impl Keys {
    fn add(&mut self, key: String) {
        if self.seen.insert(key.clone()) {
            self.order.push(key);
        }
    }
    fn len(&self) -> usize {
        self.order.len()
    }
}

enum Read {
    Ok(String),
    Absent,
    Refused,
}

fn read_in(dir: &Path, relative: &str, cap: u64) -> std::io::Result<Read> {
    let path = dir.join(relative);
    match real_dirs(dir, path.parent().unwrap_or(dir)) {
        Walk::Ok => {}
        Walk::Absent | Walk::NotADirectory => return Ok(Read::Absent),
        Walk::Refused => return Ok(Read::Refused),
    }
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Ok(Read::Absent),
        Err(error) => return Err(error),
    };
    if !meta.is_file() {
        return Ok(Read::Refused);
    }
    let mut bytes = Vec::new();
    std::io::Read::read_to_end(&mut std::io::Read::take(std::fs::File::open(&path)?, cap + 1), &mut bytes)?;
    if bytes.len() as u64 > cap {
        return Ok(Read::Refused);
    }
    Ok(Read::Ok(String::from_utf8_lossy(&bytes).into_owned()))
}

enum Walk {
    Ok,
    Absent,
    NotADirectory,
    Refused,
}

fn real_dirs(root: &Path, target: &Path) -> Walk {
    let Ok(rest) = target.strip_prefix(root) else { return Walk::Refused };
    let mut at = root.to_path_buf();
    for part in rest.components() {
        at.push(part);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_dir() => {}
            Ok(meta) if meta.file_type().is_symlink() => return Walk::Refused,
            Ok(_) => return Walk::NotADirectory,
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory) => return Walk::Absent,
            Err(_) => return Walk::Refused,
        }
    }
    match (crate::platform::canonicalize(root), crate::platform::canonicalize(target)) {
        (Ok(root), Ok(target)) if target.starts_with(&root) => Walk::Ok,
        _ => Walk::Refused,
    }
}

fn parse(text: &str) -> Option<Value> {
    serde_json::from_str::<Value>(text).ok().filter(|value| !value.is_null())
}

fn rooted(mut manifest: Value) -> Value {
    let root = manifest.get("metadata").filter(|meta| meta.is_object()).and_then(|meta| meta.get("pluginRoot")).and_then(Value::as_str).and_then(|root| {
        if root.is_empty() || root.starts_with('/') || root.contains('\\') || root.contains(':') {
            return None;
        }
        let trimmed = root.strip_prefix("./").unwrap_or(root).trim_end_matches('/');
        if trimmed.is_empty() || trimmed == "." {
            return Some(".".to_string());
        }
        (!trimmed.split('/').any(|part| matches!(part, "" | "." | ".."))).then(|| trimmed.to_string())
    });
    let (Some(root), Some(plugins)) = (root, manifest.get_mut("plugins").and_then(Value::as_array_mut)) else { return manifest };
    static BARE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9][-A-Za-z0-9._]*$").expect("valid regex"));
    for plugin in plugins.iter_mut().filter(|plugin| plugin.is_object()) {
        let Some(source) = plugin.get("source").and_then(Value::as_str).filter(|source| BARE.is_match(source) && !source.contains("..")) else { continue };
        let source = if root == "." { format!("./{source}") } else { format!("./{root}/{source}") };
        plugin["source"] = Value::String(source);
    }
    manifest
}

fn plugin_paths(dir: &Path) -> std::io::Result<Option<PluginPaths>> {
    let Read::Ok(text) = read_in(dir, MANIFEST, MANIFEST_CAP)? else { return Ok(None) };
    let Some(manifest) = parse(&text).map(rooted) else { return Ok(None) };
    let Some(plugins) = manifest.get("plugins").and_then(Value::as_array) else { return Ok(None) };
    let mut paths = Keys::default();
    let mut at_root: Vec<Value> = Vec::new();
    for plugin in plugins {
        let Some(source) = plugin.get("source").and_then(Value::as_str) else { continue };
        let key = if source == "." { Some(String::new()) } else if source.starts_with("./") { relative_key(source) } else { None };
        match key {
            Some(key) if key.is_empty() => {
                let mut rest = plugin.clone();
                if let Some(map) = rest.as_object_mut() {
                    map.remove("source");
                }
                at_root.push(rest);
            }
            Some(key) => paths.add(key),
            None => {}
        }
    }
    if at_root.is_empty() {
        return Ok((paths.len() <= MAX_PATHS).then(|| PluginPaths { paths: paths.order, root_files: None }));
    }
    if !matches!(read_in(dir, "SKILL.md", FILE_CAP)?, Read::Absent) {
        return Ok(None);
    }
    let mut named = Keys::default();
    for entry in &at_root {
        if !mentions(&mut named, entry, true) {
            return Ok(None);
        }
    }
    let files: Vec<&str> = ROOT_MANIFESTS.iter().chain(ROOT_FILES.iter()).copied().collect();
    for (index, file) in files.iter().enumerate() {
        let text = match read_in(dir, file, FILE_CAP)? {
            Read::Absent => continue,
            Read::Ok(text) => parse(&text),
            Read::Refused => None,
        };
        let Some(value) = text else { return Ok(None) };
        if !mentions(&mut named, &value, index < ROOT_MANIFESTS.len()) {
            return Ok(None);
        }
    }
    for folder in ROOT_FOLDERS {
        paths.add(folder.to_string());
    }
    for key in named.order {
        paths.add(key);
    }
    if paths.len() > MAX_PATHS {
        return Ok(None);
    }
    let mut tops = Keys::default();
    let listed = std::iter::once(MANIFEST.to_string()).chain(files.iter().map(|file| file.to_string()));
    for key in listed.filter_map(|file| relative_key(&file)).chain(paths.order.iter().cloned()) {
        if !key.is_empty() {
            tops.add(key.split('/').next().unwrap_or("").to_string());
        }
    }
    Ok(Some(PluginPaths { paths: paths.order, root_files: Some(tops.order) }))
}

static REFERENCE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"(?:(?:^|[^.0-9A-Za-z_])\.|(?:\$(?:env:)?\{?|%)CLAUDE_PLUGIN_ROOT[}%]?["']?)[/\\]([^\s"'`$,;:()\[\]{}\\]+)"#).expect("valid regex")
});

fn mentions(keys: &mut Keys, value: &Value, root_counts: bool) -> bool {
    let mut stack = vec![value];
    while let Some(value) = stack.pop() {
        match value {
            Value::Object(map) => stack.extend(map.values()),
            Value::Array(items) => stack.extend(items.iter()),
            Value::String(text) => {
                let mut found: Vec<&str> = REFERENCE.captures_iter(text).filter_map(|captures| captures.get(1).map(|m| m.as_str())).collect();
                let whole = text == "." || text.starts_with("./") || text.starts_with(".\\");
                if whole {
                    found.push(text);
                }
                for reference in found {
                    match relative_key(reference) {
                        Some(key) if key.is_empty() => {
                            if root_counts && reference == text {
                                return false;
                            }
                        }
                        Some(key) => {
                            keys.add(key);
                            if keys.len() > MAX_PATHS {
                                return false;
                            }
                        }
                        None => {}
                    }
                }
            }
            _ => {}
        }
    }
    true
}

fn absolute_anywhere(target: &str) -> bool {
    let bytes = target.as_bytes();
    target.starts_with('/') || target.starts_with('\\') || (bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'/' | b'\\'))
}

fn link_targets(dir: &Path, git: &git_env::PluginGit) -> Option<Vec<String>> {
    let links = super::tracked(dir, git, "120000", None)?;
    let parents: HashSet<PathBuf> = links.iter().map(|link| dir.join(link).parent().map(Path::to_path_buf).unwrap_or_else(|| dir.to_path_buf())).collect();
    if parents.iter().any(|parent| !matches!(real_dirs(dir, parent), Walk::Ok)) {
        crate::skills::debug_log_at("WARN", "A tracked link in the marketplace clone is not under real directories, fetching every submodule");
        return None;
    }
    let mut targets = Vec::new();
    for link in &links {
        let target = match std::fs::read_link(dir.join(link)) {
            Ok(target) => target,
            Err(error) if crate::platform::errno(&error) == Some(libc::EINVAL) => continue,
            Err(_) => return None,
        };
        let target = target.to_string_lossy();
        if absolute_anywhere(&target) {
            continue;
        }
        let parent = link.rsplit_once('/').map_or(".", |(parent, _)| parent);
        if let Some(key) = relative_key(&format!("{parent}/{target}")) {
            targets.push(key);
        }
    }
    Some(targets)
}

fn mentioned(dir: &Path, git: &git_env::PluginGit, timeout: Duration, submodules: &[String], files: &[String]) -> Option<bool> {
    let mut seen = HashSet::new();
    let mut patterns = Vec::new();
    for submodule in submodules {
        for spelling in [submodule.clone(), submodule.replace('/', "\\"), submodule.replace('/', "\\\\")] {
            if seen.insert(spelling.clone()) {
                patterns.push(spelling);
            }
        }
    }
    if patterns.iter().chain(files.iter()).cloned().collect::<Vec<_>>().join(" ").len() > PATHSPEC_CHARS {
        return None;
    }
    let mut command = crate::platform::command("git");
    command.current_dir(dir).args(&git.in_checkout_args).args(["grep", "--cached", "-q", "-a", "-i", "-F"]);
    for pattern in &patterns {
        command.arg("-e").arg(pattern);
    }
    command.arg("--").args(files.iter().map(|file| format!(":(literal,icase){file}")));
    git.env.apply(&mut command);
    for name in ["GIT_LITERAL_PATHSPECS", "GIT_GLOB_PATHSPECS", "GIT_NOGLOB_PATHSPECS", "GIT_ICASE_PATHSPECS"] {
        command.env(name, "0");
    }
    crate::sandbox::helper_env::launch(&mut command);
    let run = git_env::run_with_timeout(&mut command, Some(timeout)).ok()?;
    match (run.timed_out, run.output.status.code()) {
        (false, Some(0)) => Some(true),
        (false, Some(1)) => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "init.defaultBranch=main", "-c", "core.hooksPath=/dev/null"])
            .args(args)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    struct Clone(PathBuf);

    impl Drop for Clone {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn clone_with(manifest: &str, extra: &[(&str, &str)]) -> Clone {
        let temp = Clone(std::env::temp_dir().join(format!("marketplace-submodules-{}", uuid::Uuid::new_v4())));
        let dir = temp.0.as_path();
        std::fs::create_dir_all(dir.join(".claude-plugin")).unwrap();
        git(dir, &["init", "-q"]);
        std::fs::write(dir.join(".claude-plugin/marketplace.json"), manifest).unwrap();
        for (path, text) in extra {
            if let Some(parent) = Path::new(path).parent() {
                std::fs::create_dir_all(dir.join(parent)).unwrap();
            }
            std::fs::write(dir.join(path), text).unwrap();
        }
        let names = ["plugins/alpha", "plugins/beta", "vendor/gamma"];
        let modules: String = names.iter().map(|name| format!("[submodule \"{name}\"]\n\tpath = {name}\n\turl = https://example.invalid/{name}.git\n")).collect();
        std::fs::write(dir.join(".gitmodules"), modules).unwrap();
        git(dir, &["add", "-A"]);
        for name in names {
            git(dir, &["update-index", "--add", "--cacheinfo", &format!("160000,{},{name}", "a".repeat(40))]);
        }
        git(dir, &["commit", "-q", "-m", "init"]);
        temp
    }

    fn picked(dir: &Path) -> Option<Vec<String>> {
        let git = git_env::plugin_git(dir, &git_env::SshSettings { command: None, variant: None });
        let declared = declared_paths(dir, &git).expect("readable .gitmodules");
        let recorded = super::super::tracked(dir, &git, "160000", None).expect("listed");
        let both: Vec<String> = declared.into_iter().filter(|path| recorded.contains(path)).collect();
        needed(dir, &both, &git, Instant::now() + Duration::from_secs(30))
    }

    #[test]
    fn only_the_submodules_a_listed_plugin_lives_in_are_fetched() {
        let temp = clone_with(r#"{"name":"m","owner":{"name":"o"},"plugins":[{"name":"a","source":"./Plugins/Alpha"},{"name":"g","source":"git-elsewhere"}]}"#, &[]);
        assert_eq!(picked(&temp.0), Some(vec!["plugins/alpha".to_string()]));
    }

    #[test]
    fn a_plugin_root_above_every_submodule_fetches_them_all() {
        let temp = clone_with(r#"{"name":"m","owner":{"name":"o"},"metadata":{"pluginRoot":"./plugins"},"plugins":[{"name":"a","source":"alpha"},{"name":"b","source":"./plugins"}]}"#, &[]);
        assert_eq!(picked(&temp.0), Some(vec!["plugins/alpha".to_string(), "plugins/beta".to_string()]));
    }

    #[test]
    fn a_root_plugin_fetches_none_unless_its_files_name_a_submodule() {
        let manifest = r#"{"name":"m","owner":{"name":"o"},"plugins":[{"name":"r","source":"./"}]}"#;
        let temp = clone_with(manifest, &[(".mcp.json", r#"{"mcpServers":{"s":{"command":"node"}}}"#)]);
        assert_eq!(picked(&temp.0), Some(vec![]));
        let temp = clone_with(manifest, &[(".mcp.json", r#"{"mcpServers":{"s":{"command":"${CLAUDE_PLUGIN_ROOT}/vendor/gamma/run.js"}}}"#)]);
        assert_eq!(picked(&temp.0), None, "a root plugin naming a submodule fetches every submodule");
        let temp = clone_with(manifest, &[("commands/run.md", "uses vendor/gamma at runtime")]);
        assert_eq!(picked(&temp.0), None, "a mention git grep finds fetches every submodule");
    }

    #[test]
    fn an_unreadable_manifest_or_a_root_skill_fetches_every_submodule() {
        let temp = clone_with("{not json", &[]);
        assert_eq!(picked(&temp.0), None);
        let temp = clone_with(r#"{"name":"m","owner":{"name":"o"},"plugins":[{"name":"r","source":"."}]}"#, &[("SKILL.md", "---\nname: x\n---\n")]);
        assert_eq!(picked(&temp.0), None);
    }

    #[test]
    fn the_clone_fetches_its_plugin_submodule_and_refuses_one_off_its_recorded_commit() {
        let root = Clone(std::env::temp_dir().join(format!("marketplace-submodules-{}", uuid::Uuid::new_v4())));
        let (upstream, parent, clone) = (root.0.join("upstream"), root.0.join("parent"), root.0.join("clone"));
        for dir in [&upstream, &parent] {
            std::fs::create_dir_all(dir).unwrap();
            git(dir, &["init", "-q"]);
        }
        std::fs::write(upstream.join("README.md"), "one").unwrap();
        git(&upstream, &["add", "-A"]);
        git(&upstream, &["commit", "-q", "-m", "one"]);
        let first = git(&upstream, &["rev-parse", "HEAD"]).trim().to_string();
        std::fs::create_dir_all(parent.join(".claude-plugin")).unwrap();
        std::fs::write(parent.join(".claude-plugin/marketplace.json"), r#"{"name":"m","owner":{"name":"o"},"plugins":[{"name":"a","source":"./plugins/alpha"}]}"#).unwrap();
        let url = upstream.display().to_string();
        git(&parent, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &url, "plugins/alpha"]);
        git(&parent, &["-c", "protocol.file.allow=always", "submodule", "add", "-q", &url, "vendor/gamma"]);
        git(&parent, &["add", "-A"]);
        git(&parent, &["commit", "-q", "-m", "init"]);
        git(&root.0, &["clone", "-q", "--no-recurse-submodules", &parent.display().to_string(), "clone"]);

        let mut pinned = git_env::plugin_git(&root.0, &git_env::SshSettings { command: None, variant: None });
        pinned.in_checkout_args.extend(["-c".to_string(), "protocol.file.allow=always".to_string()]);
        assert!(matches!(fetch(&clone, &pinned, Instant::now() + Duration::from_secs(60)), Fetched::Done));
        assert_eq!(git(&clone.join("plugins/alpha"), &["rev-parse", "HEAD"]).trim(), first);
        assert!(std::fs::read_dir(clone.join("vendor/gamma")).map_or(true, |mut entries| entries.next().is_none()), "a submodule no plugin lives in is not fetched");
        std::fs::write(upstream.join("README.md"), "two").unwrap();
        git(&upstream, &["commit", "-q", "-am", "two"]);
        let second = git(&upstream, &["rev-parse", "HEAD"]).trim().to_string();

        git(&clone.join("plugins/alpha"), &["-c", "protocol.file.allow=always", "fetch", "-q", "origin", &second]);
        git(&clone.join("plugins/alpha"), &["checkout", "-q", &second]);
        let refusal = super::super::submodule_refusal(&clone, &pinned).expect("a submodule off its recorded commit is refused");
        assert_eq!(refusal, format!("SHA pin verification failed: submodule \u{201c}plugins/alpha\u{201d} is on commit {second}, but its parent repository records {first}. The submodule's remote may have removed the recorded commit, or have a branch named after it. Refusing to use this repository; ask the repository's maintainer to fix the submodule."));
    }

    #[test]
    fn relative_keys_fold_case_and_refuse_climbing_out() {
        assert_eq!(relative_key("./Plugins//Alpha/"), Some("plugins/alpha".into()));
        assert_eq!(relative_key("."), Some(String::new()));
        assert_eq!(relative_key("a/../../b"), None);
        assert_eq!(relative_key("/../x"), Some("x".into()));
        assert_eq!(relative_key(".\\tools\\bin"), Some("tools/bin".into()));
    }
}
