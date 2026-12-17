use std::collections::HashSet;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use parking_lot::Mutex;

pub(super) const LIMIT: usize = 15;
const TOP_LEVEL_CAP: usize = 100;
const MAX_QUERY: usize = 64;
const SCORE_MATCH: f64 = 16.0;
const BOUNDARY: f64 = 8.0;
const CAMEL: f64 = 6.0;
const CONSECUTIVE: f64 = 4.0;
const FIRST_CHAR: f64 = 8.0;
const GAP_START: f64 = 3.0;
const GAP_EXTENSION: f64 = 1.0;
const FRESH_FOR: Duration = Duration::from_millis(5_000);
const SLOW_SCAN: Duration = Duration::from_millis(1_000);
const TRACKED_TIMEOUT: Duration = Duration::from_millis(5_000);
const UNTRACKED_TIMEOUT: Duration = Duration::from_millis(10_000);
const WALK_TIMEOUT: Duration = Duration::from_millis(10_000);
const MARKDOWN_TIMEOUT: Duration = Duration::from_millis(3_000);
const CONFIG_FOLDERS: [&str; 6] = ["commands", "agents", "output-styles", "skills", "workflows", "routines"];
const VCS_DIRS: [&str; 6] = [".git", ".svn", ".hg", ".bzr", ".jj", ".sl"];

struct Rule {
    glob: globset::GlobMatcher,
    negative: bool,
    dir_only: bool,
}

#[derive(Default)]
pub(super) struct Ignore {
    rules: Vec<Rule>,
}

impl Ignore {
    fn add(&mut self, line: &str) {
        if line.trim().is_empty() || line.starts_with('#') || (line.ends_with('\\') && !line.ends_with("\\\\")) {
            return;
        }
        let mut pattern = trim_unescaped_trailing_spaces(line);
        let negative = pattern.starts_with('!');
        if negative {
            pattern = &pattern[1..];
        }
        let pattern = pattern.strip_prefix('\\').filter(|rest| rest.starts_with('#') || rest.starts_with('!')).unwrap_or(pattern);
        let dir_only = pattern.ends_with('/');
        let body = pattern.trim_end_matches('/');
        if body.is_empty() {
            return;
        }
        let anchored = body.starts_with('/') || body.contains('/');
        let body = body.trim_start_matches('/');
        let source = if anchored { body.to_string() } else { format!("**/{body}") };
        let Ok(glob) = globset::GlobBuilder::new(&source).literal_separator(true).backslash_escape(true).build() else {
            return;
        };
        self.rules.push(Rule { glob: glob.compile_matcher(), negative, dir_only });
    }

    fn read(&mut self, file: &Path) -> bool {
        let Ok(text) = std::fs::read_to_string(file) else { return false };
        for line in text.split('\n') {
            self.add(line.strip_suffix('\r').unwrap_or(line));
        }
        true
    }

    fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    fn decide(&self, path: &str, dir: bool) -> Option<bool> {
        self.rules
            .iter()
            .rev()
            .find(|rule| (dir || !rule.dir_only) && rule.glob.is_match(path))
            .map(|rule| !rule.negative)
    }

    fn ignores(&self, path: &str) -> bool {
        let mut end = 0;
        while let Some(at) = path[end..].find('/') {
            let parent = &path[..end + at];
            if self.decide(parent, true) == Some(true) {
                return true;
            }
            end += at + 1;
        }
        self.decide(path, false) == Some(true)
    }
}

fn trim_unescaped_trailing_spaces(line: &str) -> &str {
    let mut end = line.len();
    while end > 0 && line.as_bytes()[end - 1] == b' ' {
        if end >= 2 && line.as_bytes()[end - 2] == b'\\' {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

fn testable(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.starts_with("./") && !path.starts_with("../") && !path.chars().all(|c| c == '.')
}

fn ignore_rules(root: &Path, cwd: &Path) -> Option<Ignore> {
    let mut rules = Ignore::default();
    let mut dirs = vec![root];
    if cwd != root {
        dirs.push(cwd);
    }
    let mut found = false;
    for dir in dirs {
        for name in [".ignore", ".rgignore"] {
            found |= rules.read(&dir.join(name));
        }
    }
    found.then_some(rules)
}

fn apply_ignore(rules: &Ignore, paths: Vec<String>) -> Vec<String> {
    paths.into_iter().filter(|path| !testable(path) || !rules.ignores(path)).collect()
}

pub(super) struct Index {
    paths: Vec<String>,
    original: Vec<Vec<u16>>,
    lower: Vec<Vec<u16>>,
    char_bits: Vec<i32>,
    path_lens: Vec<u16>,
    name_starts: Vec<u16>,
    name_char_bits: Vec<i32>,
    top_level: Vec<String>,
}

struct Candidate {
    path: usize,
    fuzz: f64,
}

impl Index {
    fn new(list: Vec<String>) -> Self {
        let mut seen = HashSet::new();
        let paths: Vec<String> = list.into_iter().filter(|path| !path.is_empty() && seen.insert(path.clone())).collect();
        let mut index = Index {
            original: Vec::with_capacity(paths.len()),
            lower: Vec::with_capacity(paths.len()),
            char_bits: Vec::with_capacity(paths.len()),
            path_lens: Vec::with_capacity(paths.len()),
            name_starts: Vec::with_capacity(paths.len()),
            name_char_bits: Vec::with_capacity(paths.len()),
            top_level: top_level(&paths),
            paths: Vec::new(),
        };
        for path in &paths {
            index.index_path(path);
        }
        index.paths = paths;
        index
    }

    fn index_path(&mut self, path: &str) {
        let original: Vec<u16> = path.encode_utf16().collect();
        let lower: Vec<u16> = path.to_lowercase().encode_utf16().collect();
        let len = lower.len();
        let (mut bits, mut name_start, mut name_bits) = (0i32, 0usize, 0i32);
        for (at, &unit) in lower.iter().enumerate() {
            if (97..=122).contains(&unit) {
                bits |= 1 << (unit - 97);
                name_bits |= 1 << (unit - 97);
            } else if (unit == 47 || unit == 92) && at + 1 < len {
                name_start = at + 1;
                name_bits = 0;
            }
        }
        self.char_bits.push(bits);
        self.path_lens.push(len as u16);
        self.name_starts.push(if len == original.len() { name_start as u16 } else { 0 });
        self.name_char_bits.push(name_bits);
        self.original.push(original);
        self.lower.push(lower);
    }

    pub(super) fn search(&self, query: &str, limit: usize) -> Vec<(String, f64)> {
        if limit == 0 {
            return Vec::new();
        }
        if query.is_empty() {
            return self.top_level.iter().take(limit).map(|path| (path.clone(), 0.0)).collect();
        }
        let typed: Vec<u16> = query.encode_utf16().collect();
        let lowered: Vec<u16> = query.to_lowercase().encode_utf16().collect();
        let sensitive = typed != lowered;
        let pattern = if sensitive { &typed } else { &lowered };
        let count = pattern.len().min(MAX_QUERY);
        let pattern = &pattern[..count];
        let mut wanted = 0i32;
        for &unit in pattern {
            if (97..=122).contains(&unit) {
                wanted |= 1 << (unit - 97);
            }
        }
        let ceiling = count as f64 * (SCORE_MATCH + BOUNDARY) + FIRST_CHAR + 32.0;
        let mut top: Vec<Candidate> = Vec::new();
        let mut floor = f64::NEG_INFINITY;
        let mut spots = [0usize; MAX_QUERY];
        let mut name_spots = [0usize; MAX_QUERY];
        'paths: for index in 0..self.paths.len() {
            if self.char_bits[index] & wanted != wanted {
                continue;
            }
            let text = if sensitive { &self.original[index] } else { &self.lower[index] };
            let Some(mut found) = index_of(text, pattern[0], 0) else { continue };
            spots[0] = found;
            let (mut gaps, mut runs, mut last) = (0.0, 0.0, found);
            for (slot, &unit) in pattern.iter().enumerate().skip(1) {
                let Some(next) = index_of(text, unit, last + 1) else { continue 'paths };
                found = next;
                spots[slot] = found;
                let gap = found - last - 1;
                if gap == 0 {
                    runs += CONSECUTIVE;
                } else {
                    gaps += GAP_START + gap as f64 * GAP_EXTENSION;
                }
                last = found;
            }
            let name_start = self.name_starts[index] as usize;
            let name_score = if gaps > 0.0 && spots[0] < name_start && self.name_char_bits[index] & wanted == wanted {
                name_match(text, pattern, name_start, &mut name_spots)
            } else {
                f64::NEG_INFINITY
            };
            if top.len() == limit && ceiling + (runs - gaps).max(name_score) <= floor {
                continue;
            }
            let original = &self.original[index];
            let mut score = runs - gaps + boundaries(original, &spots[..count]);
            if name_score != f64::NEG_INFINITY {
                let named = name_score + boundaries(original, &name_spots[..count]);
                if named >= score {
                    score = named;
                }
            }
            score += count as f64 * SCORE_MATCH + (32.0 - (self.path_lens[index] >> 2) as f64).max(0.0);
            if top.len() < limit {
                top.push(Candidate { path: index, fuzz: score });
                if top.len() == limit {
                    top.sort_by(|a, b| a.fuzz.total_cmp(&b.fuzz));
                    floor = top[0].fuzz;
                }
            } else if score > floor {
                let at = top.partition_point(|candidate| candidate.fuzz < score);
                top.insert(at, Candidate { path: index, fuzz: score });
                top.remove(0);
                floor = top[0].fuzz;
            }
        }
        top.sort_by(|a, b| b.fuzz.total_cmp(&a.fuzz));
        let shown = top.len().max(1) as f64;
        top.iter()
            .enumerate()
            .map(|(rank, candidate)| {
                let path = &self.paths[candidate.path];
                let base = rank as f64 / shown;
                let score = if path.contains("test") { (base * 1.05).min(1.0) } else { base };
                (path.clone(), score)
            })
            .collect()
    }
}

fn index_of(text: &[u16], unit: u16, from: usize) -> Option<usize> {
    text.get(from..)?.iter().position(|&candidate| candidate == unit).map(|at| at + from)
}

fn name_match(text: &[u16], pattern: &[u16], start: usize, spots: &mut [usize]) -> f64 {
    let mut score = 0.0;
    let mut last = start as isize - 1;
    for (slot, &unit) in pattern.iter().enumerate() {
        let Some(found) = index_of(text, unit, (last + 1) as usize) else { return f64::NEG_INFINITY };
        spots[slot] = found;
        let gap = found as isize - last - 1;
        if slot > 0 {
            score += if gap == 0 { CONSECUTIVE } else { -(GAP_START + gap as f64 * GAP_EXTENSION) };
        }
        last = found as isize;
    }
    score
}

fn boundaries(path: &[u16], spots: &[usize]) -> f64 {
    spots.iter().enumerate().map(|(slot, &at)| boundary(path, at, slot == 0)).sum()
}

fn boundary(path: &[u16], at: usize, first: bool) -> f64 {
    if at == 0 {
        return if first { FIRST_CHAR } else { 0.0 };
    }
    let before = path[at - 1];
    if matches!(before, 47 | 92 | 45 | 95 | 46 | 32) {
        return BOUNDARY;
    }
    if (97..=122).contains(&before) && path.get(at).is_some_and(|unit| (65..=90).contains(unit)) {
        return CAMEL;
    }
    0.0
}

fn top_level(paths: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut set = HashSet::new();
    for path in paths {
        let head = path.split(['/', '\\']).next().unwrap_or("");
        if !head.is_empty() && set.insert(head.to_string()) {
            seen.push(head.to_string());
            if seen.len() >= TOP_LEVEL_CAP {
                break;
            }
        }
    }
    seen.sort_by(|a, b| {
        let (wide_a, wide_b) = (a.encode_utf16().count(), b.encode_utf16().count());
        wide_a.cmp(&wide_b).then_with(|| a.encode_utf16().cmp(b.encode_utf16()))
    });
    seen.truncate(TOP_LEVEL_CAP);
    seen
}

pub(super) fn git_root(cwd: &Path) -> Option<PathBuf> {
    let mut dir = Some(cwd);
    while let Some(current) = dir {
        if std::fs::symlink_metadata(current.join(".git")).is_ok_and(|meta| meta.is_dir() || meta.is_file()) {
            return Some(current.to_path_buf());
        }
        dir = current.parent();
    }
    None
}

fn git_index_mtime(cwd: &Path) -> Option<SystemTime> {
    std::fs::metadata(git_root(cwd)?.join(".git").join("index")).ok()?.modified().ok()
}

fn run(program: &str, args: &[&str], dir: &Path, timeout: Duration) -> Option<String> {
    let mut child = crate::platform::command(program)
        .args(args)
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = stdout.read_to_end(&mut out);
        out
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    let out = reader.join().ok()?;
    status.success().then(|| String::from_utf8_lossy(&out).into_owned())
}

fn relative(from: &Path, to: &Path) -> String {
    let from: Vec<Component> = from.components().collect();
    let to: Vec<Component> = to.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut parts: Vec<String> = vec!["..".to_string(); from.len() - shared];
    parts.extend(to[shared..].iter().map(|part| part.as_os_str().to_string_lossy().into_owned()));
    parts.join("/")
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

fn from_root(paths: Vec<String>, root: &Path, cwd: &Path) -> Vec<String> {
    if root == cwd {
        return paths;
    }
    paths.into_iter().map(|path| relative(cwd, &normalize(&root.join(path)))).collect()
}

fn lines(stdout: &str) -> Vec<String> {
    stdout.trim().split('\n').filter(|line| !line.is_empty()).map(str::to_string).collect()
}

fn tracked_files(root: &Path, cwd: &Path) -> Option<Vec<String>> {
    let stdout = run("git", &["-c", "core.quotepath=false", "ls-files", "--recurse-submodules"], root, TRACKED_TIMEOUT)?;
    let files = from_root(lines(&stdout), root, cwd);
    Some(match ignore_rules(root, cwd) {
        Some(rules) => apply_ignore(&rules, files),
        None => files,
    })
}

fn untracked_files(root: &Path, cwd: &Path, respect_gitignore: bool) -> Option<Vec<String>> {
    let args: &[&str] = if respect_gitignore {
        &["-c", "core.quotepath=false", "ls-files", "--others", "--exclude-standard"]
    } else {
        &["-c", "core.quotepath=false", "ls-files", "--others"]
    };
    let stdout = run("git", args, root, UNTRACKED_TIMEOUT)?;
    let files = from_root(lines(&stdout), root, cwd);
    Some(match ignore_rules(root, cwd) {
        Some(rules) if !files.is_empty() => apply_ignore(&rules, files),
        _ => files,
    })
}

fn walk_files(root: &Path) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut visited = HashSet::new();
    let mut layers: Vec<(String, Ignore)> = Vec::new();
    let deadline = Instant::now() + WALK_TIMEOUT;
    walk(root, "", &mut layers, &mut visited, &mut out, deadline);
    (Instant::now() < deadline).then_some(out)
}

fn walk(dir: &Path, rel: &str, layers: &mut Vec<(String, Ignore)>, visited: &mut HashSet<PathBuf>, out: &mut Vec<String>, deadline: Instant) {
    if Instant::now() >= deadline {
        return;
    }
    let Ok(real) = crate::platform::canonicalize(dir) else { return };
    if !visited.insert(real) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut own = Ignore::default();
    own.read(&dir.join(".ignore"));
    own.read(&dir.join(".rgignore"));
    let pushed = !own.is_empty();
    if pushed {
        layers.push((rel.to_string(), own));
    }
    let mut entries: Vec<(String, PathBuf)> = entries.flatten().map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path())).collect();
    // The non-git file walker consumes its directory stack last-in-first-out.
    // Equal fuzzy scores retain that traversal order.
    entries.sort();
    for (name, path) in entries.into_iter().rev() {
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        let is_dir = meta.is_dir();
        if is_dir && VCS_DIRS.contains(&name.as_str()) {
            continue;
        }
        let child = if rel.is_empty() { name } else { format!("{rel}/{name}") };
        let ignored = layers.iter().rev().find_map(|(base, rules)| {
            let local = if base.is_empty() { child.as_str() } else { child.strip_prefix(base.as_str())?.strip_prefix('/')? };
            rules.decide(local, is_dir)
        });
        if ignored == Some(true) {
            continue;
        }
        if is_dir {
            walk(&path, &child, layers, visited, out, deadline);
        } else if meta.is_file() {
            out.push(child);
        }
    }
    if pushed {
        layers.pop();
    }
}

fn markdown_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let deadline = Instant::now() + MARKDOWN_TIMEOUT;
    let mut found = Vec::new();
    let mut visited = HashSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        if Instant::now() >= deadline {
            return;
        }
        let Ok(real) = crate::platform::canonicalize(&current) else { continue };
        if !visited.insert(real) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&current) else { continue };
        let mut entries: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        entries.sort();
        let mut dirs = Vec::new();
        for path in entries {
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if meta.is_dir() {
                dirs.push(path);
            } else if meta.is_file() && path.extension().is_some_and(|ext| ext == "md") {
                found.push(path);
            }
        }
        stack.extend(dirs.into_iter().rev());
    }
    out.extend(found);
}

fn project_folders(cwd: &Path, folder: &str) -> Vec<PathBuf> {
    let home = crate::platform::home_dir().map(|home| normalize(&home));
    let root = git_root(cwd);
    let mut dirs = Vec::new();
    let mut current = normalize(cwd);
    loop {
        if home.as_deref() == Some(current.as_path()) {
            break;
        }
        dirs.push(current.join(".claude").join(folder));
        if root.as_deref() == Some(current.as_path()) {
            break;
        }
        let Some(parent) = current.parent().map(Path::to_path_buf) else { break };
        current = parent;
    }
    dirs.into_iter().filter(|dir| dir.is_dir()).collect()
}

fn config_files(cwd: &Path, additional: &[PathBuf]) -> Vec<String> {
    let mut out = Vec::new();
    for folder in CONFIG_FOLDERS {
        let mut found = Vec::new();
        markdown_files(&crate::managed_settings::root().join(".claude").join(folder), &mut found);
        markdown_files(&crate::config::config_dir().join(folder), &mut found);
        let project = project_folders(cwd, folder);
        if folder == "agents" {
            for dir in additional {
                let extra = dir.join(".claude").join(folder);
                if !project.contains(&extra) {
                    markdown_files(&extra, &mut found);
                }
            }
        }
        for dir in &project {
            markdown_files(dir, &mut found);
        }
        let mut inodes = HashSet::new();
        for path in found {
            let key = inode(&path);
            if key.is_some_and(|key| !inodes.insert(key)) {
                continue;
            }
            out.push(path.to_string_lossy().into_owned());
        }
    }
    out
}

#[cfg(unix)]
fn inode(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|meta| (meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn inode(_: &Path) -> Option<(u64, u64)> {
    None
}

fn dirname(path: &str) -> &str {
    match path.rfind('/') {
        None => ".",
        Some(0) => "/",
        Some(at) => &path[..at],
    }
}

fn folders_of(paths: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for path in paths {
        let mut dir = dirname(path);
        while dir != "." && !seen.contains(dir) {
            let parent = dirname(dir);
            if parent == dir {
                break;
            }
            seen.insert(dir.to_string());
            out.push(format!("{dir}/"));
            dir = parent;
        }
    }
    out
}

fn respect_gitignore() -> bool {
    crate::config::read_global_root()
        .get("respectGitignore")
        .and_then(serde_json::Value::as_bool)
        .or_else(|| {
            crate::config::setting_by_source("respectGitignore")
                .into_iter()
                .rev()
                .find_map(|(_, value)| value.as_bool())
        })
        .unwrap_or(true)
}

#[derive(Default)]
struct State {
    index: Option<Arc<Index>>,
    refreshing: bool,
    untracked_running: bool,
    generation: u64,
    last_refresh: Option<Instant>,
    last_scan: Option<Duration>,
    last_git_index: Option<SystemTime>,
}

static STATE: std::sync::LazyLock<Mutex<State>> = std::sync::LazyLock::new(Mutex::default);

pub(super) fn generation() -> u64 {
    STATE.lock().generation
}

fn defer_home_scan(cwd: &Path, home: &Path) -> bool {
    cwd == home || crate::platform::canonicalize(cwd).ok().zip(crate::platform::canonicalize(home).ok())
        .is_some_and(|(cwd, home)| cwd == home)
}

pub(super) fn prewarm(cwd: &Path, additional: &[PathBuf]) {
    // On macOS the recursive fallback can prompt for Documents, Desktop, etc.
    // Wait for an actual file query when launched at home.
    if cfg!(target_os = "macos") && crate::platform::home_dir().is_some_and(|home| defer_home_scan(cwd, &home)) {
        return;
    }
    refresh(cwd, additional);
}

pub(super) fn refresh(cwd: &Path, additional: &[PathBuf]) {
    let mut state = STATE.lock();
    if state.refreshing {
        return;
    }
    let mtime = git_index_mtime(cwd);
    if state.index.is_some() {
        if mtime.is_none() && state.last_refresh.is_some() && state.last_scan.is_some_and(|scan| scan > SLOW_SCAN) {
            return;
        }
        let repo_changed = mtime.is_some() && mtime != state.last_git_index;
        if !repo_changed && state.last_refresh.is_some_and(|at| at.elapsed() < FRESH_FOR) {
            return;
        }
    }
    state.refreshing = true;
    state.index.get_or_insert_with(|| Arc::new(Index::new(Vec::new())));
    drop(state);
    let cwd = normalize(cwd);
    let additional = additional.to_vec();
    let started = Instant::now();
    std::thread::spawn(move || {
        let respect = respect_gitignore();
        let root = git_root(&cwd);
        let tracked = root.as_deref().and_then(|root| tracked_files(root, &cwd));
        let in_repo = tracked.is_some();
        // A failed listing (`getPathsForSuggestions failed`) keeps the index.
        let listed = tracked.or_else(|| walk_files(&cwd));
        let config = config_files(&cwd, &additional);
        let built = listed.as_ref().map(|listed| {
            let mut files = listed.clone();
            files.extend(config.iter().cloned());
            let folders = folders_of(&files);
            let mut list = folders.clone();
            list.extend(files);
            (Arc::new(Index::new(list)), folders)
        });
        let folders = {
            let mut state = STATE.lock();
            state.refreshing = false;
            state.generation += 1;
            // A held query reruns on the next frame (`AtMenu::refresh`).
            crate::tui::frame_clock::changed();
            state.last_git_index = mtime;
            state.last_refresh = Some(Instant::now());
            state.last_scan = Some(started.elapsed());
            let Some((index, folders)) = built else { return };
            state.index = Some(index);
            if !in_repo || state.untracked_running {
                return;
            }
            state.untracked_running = true;
            folders
        };
        let untracked = root.as_deref().and_then(|root| untracked_files(root, &cwd, respect)).unwrap_or_default();
        let merged = (!untracked.is_empty()).then(|| {
            let mut merged = listed.unwrap_or_default();
            merged.extend(config);
            merged.extend(folders);
            let untracked_folders = folders_of(&untracked);
            merged.extend(untracked);
            merged.extend(untracked_folders);
            Arc::new(Index::new(merged))
        });
        let mut state = STATE.lock();
        state.untracked_running = false;
        if let Some(index) = merged {
            state.index = Some(index);
        }
    });
}

pub(super) fn ranked(paths: Vec<String>) -> Vec<(String, f64)> {
    let shown: Vec<String> = paths.into_iter().take(LIMIT).collect();
    let count = shown.len().max(1) as f64;
    shown.into_iter().enumerate().map(|(at, path)| (path, at as f64 / count)).collect()
}

fn cwd_entries(cwd: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(cwd) else { return Vec::new() };
    entries
        .flatten()
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) { format!("{name}/") } else { name }
        })
        .collect()
}

pub(crate) fn suggestions(query: &str, show_on_empty: bool, cwd: &Path, additional: &[PathBuf]) -> Vec<(String, f64)> {
    if query.is_empty() && !show_on_empty {
        return Vec::new();
    }
    if matches!(query, "" | "." | "./") {
        let entries = cwd_entries(cwd);
        refresh(cwd, additional);
        return ranked(entries);
    }
    refresh(cwd, additional);
    let mut wanted = query.strip_prefix("./").unwrap_or(query).to_string();
    if wanted.starts_with('~') {
        let home = || crate::platform::home_dir().unwrap_or_default();
        let trimmed = wanted.trim().to_string();
        wanted = if trimmed == "~" {
            normalize(&home()).to_string_lossy().into_owned()
        } else if let Some(rest) = trimmed.strip_prefix("~/") {
            normalize(&home().join(rest)).to_string_lossy().into_owned()
        } else {
            normalize(&cwd.join(&trimmed)).to_string_lossy().into_owned()
        };
    }
    let index = STATE.lock().index.clone();
    index.map(|index| index.search(&wanted, LIMIT)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_index_waits_for_a_query_but_projects_still_prewarm() {
        let home = std::env::temp_dir();
        assert!(defer_home_scan(&home, &home));
        assert!(defer_home_scan(&home.join("..").join(home.file_name().unwrap()), &home));
        assert!(!defer_home_scan(&home.join("project"), &home));
    }

    fn index(paths: &[&str]) -> Index {
        Index::new(paths.iter().map(|path| path.to_string()).collect())
    }

    #[test]
    fn closer_and_shorter_matches_rank_first() {
        let index = index(&["src/main.rs", "src/tui/mod.rs", "docs/maintenance.md", "Cargo.toml"]);
        let found: Vec<String> = index.search("main", 15).into_iter().map(|(path, _)| path).collect();
        assert_eq!(found.first().map(String::as_str), Some("src/main.rs"));
        assert!(!found.contains(&"Cargo.toml".to_string()));
    }

    #[test]
    fn scores_are_positions_and_test_paths_lose_a_little() {
        let index = index(&["a/test_x.rs", "a/x.rs"]);
        let found = index.search("x", 15);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].1, 0.0);
        assert!(found.iter().any(|(path, score)| path == "a/test_x.rs" && *score > 0.0));
    }

    #[test]
    fn folders_are_listed_deepest_first() {
        let paths = vec!["a/b/c.txt".to_string(), "a/d.txt".to_string(), "/x/y/z.md".to_string()];
        assert_eq!(folders_of(&paths), ["a/b/", "a/", "/x/y/", "/x/"]);
    }

    #[test]
    fn ignore_rules_follow_gitignore() {
        let mut rules = Ignore::default();
        for line in ["*.log", "build/", "!keep.log", "/top.txt", "# note", ""] {
            rules.add(line);
        }
        assert!(rules.ignores("a/b.log"));
        assert!(!rules.ignores("keep.log"));
        assert!(rules.ignores("build/out.js"));
        assert!(!rules.ignores("build"));
        assert!(rules.ignores("top.txt"));
        assert!(!rules.ignores("sub/top.txt"));
    }

    #[test]
    fn relative_paths_climb_out_of_subfolders() {
        assert_eq!(relative(Path::new("/r/sub"), Path::new("/r/a.txt")), "../a.txt");
        assert_eq!(relative(Path::new("/r/sub"), Path::new("/r/sub/x/y")), "x/y");
    }
}
