use crate::util::string_enum;
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

const RUN_TIMEOUT: Duration = Duration::from_millis(5000);
const OUTPUT_LIMIT: usize = 4_194_304;
const LARGE_PATCH: usize = 1_000_000;
pub const LISTED_FILES: usize = 50;
pub const PER_FILE_LIMIT: u64 = 500;
pub const LINE_LIMIT: usize = 400;
const WALK_BUDGET: usize = 512;
const PATHSPEC_BUDGET: usize = 12_000;
const STAMPED_UNTRACKED: usize = 500;

const DIFF_LEADING_ARGS: [&str; 10] = [
    "--no-optional-locks",
    "-c",
    "diff.relative=false",
    "-c",
    "core.quotePath=false",
    "diff",
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=dirty",
    "--submodule=short",
];
const PATCH_ARGS: [&str; 6] = ["--no-renames", "--src-prefix=a/", "--dst-prefix=b/", "--raw", "-z", "-p"];
const NO_LOCKS: &str = "--no-optional-locks";
const FILE_HEADER_START: &str = "diff --git ";

#[derive(Clone, Debug, PartialEq)]
pub struct Repository {
    pub toplevel: String,
    pub git_dir: String,
    pub common_dir: String,
}

string_enum! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Mode {
        Session = "session",
        Uncommitted = "uncommitted",
        Branch = "branch",
    }
}

pub const MODES: [Mode; 3] = [Mode::Session, Mode::Uncommitted, Mode::Branch];

#[derive(Clone, Debug, PartialEq)]
pub enum Source {
    WorkingTree { base: String },
    Branch { base_branch: String },
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stats {
    pub files_count: u64,
    pub lines_added: u64,
    pub lines_removed: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct FileStat {
    pub path: String,
    pub renamed_from: Option<String>,
    pub added: u64,
    pub removed: u64,
    pub is_binary: bool,
    pub is_untracked: bool,
    pub is_pre_session: bool,
    pub status: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct DiffData {
    pub repository: Repository,
    pub mode: Mode,
    pub stats: Stats,
    pub files: Vec<FileStat>,
    pub source: Source,
    pub base_ref: String,
    pub is_unborn: bool,
    pub stale_paths: Vec<String>,
    pub is_untracked_withheld: bool,
}

pub enum Outcome {
    NoRepository,
    Unavailable,
    Data(DiffData),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Hunk {
    pub old_start: i64,
    pub new_start: i64,
    pub lines: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Body {
    pub hunks: Vec<Hunk>,
    pub is_truncated: bool,
    pub is_large: bool,
}

fn empty_body() -> Body {
    Body { hunks: Vec::new(), is_truncated: false, is_large: false }
}

pub type Bodies = HashMap<String, Option<Body>>;

struct Run {
    code: i32,
    stdout: String,
    timed_out: bool,
}

fn failed_run() -> Run {
    Run { code: -1, stdout: String::new(), timed_out: false }
}

fn git(repository: Option<&Repository>, cwd: &Path, args: &[&str]) -> Run {
    let mut command = crate::platform::command("git");
    if let Some(repository) = repository {
        command.arg(format!("--git-dir={}", repository.git_dir));
        command.arg(format!("--work-tree={}", repository.toplevel));
        command.current_dir(&repository.toplevel);
    } else {
        command.current_dir(cwd);
    }
    command
        .args(args)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let Ok(mut child) = crate::sandbox::helper_env::launch(&mut command).spawn() else { return failed_run() };
    let Some(mut stdout) = child.stdout.take() else { return failed_run() };
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let deadline = Instant::now() + RUN_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(5)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader.join().unwrap_or_default();
    match status {
        Some(status) => Run {
            code: status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&bytes).into_owned(),
            timed_out: false,
        },
        None => Run { timed_out: true, ..failed_run() },
    }
}

fn complete(text: &str, terminator: char) -> bool {
    (text.is_empty() || text.ends_with(terminator)) && text.len() < OUTPUT_LIMIT - 3
}

fn listed(run: &Run) -> bool {
    run.code == 0 && complete(&run.stdout, '\0')
}

fn args<'a>(lead: &[&'a str], rest: &[&'a str]) -> Vec<&'a str> {
    let mut all = lead.to_vec();
    all.extend_from_slice(rest);
    all
}

fn repository_of(cwd: &Path) -> Result<Option<Repository>, ()> {
    let run = git(
        None,
        cwd,
        &[NO_LOCKS, "rev-parse", "--path-format=absolute", "--show-toplevel", "--git-dir", "--git-common-dir"],
    );
    if run.timed_out {
        return Err(());
    }
    let lines: Vec<&str> = run.stdout.split('\n').filter(|line| !line.is_empty()).collect();
    let absolute = |line: &&str| line.starts_with('/') || is_windows_absolute(line);
    Ok((run.code == 0 && lines.len() == 3 && lines.iter().all(absolute)).then(|| Repository {
        toplevel: lines[0].to_string(),
        git_dir: lines[1].to_string(),
        common_dir: lines[2].to_string(),
    }))
}

fn is_windows_absolute(path: &str) -> bool {
    let bytes = path.as_bytes();
    bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && matches!(bytes[2], b'\\' | b'/')
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    File,
    Dir,
    Other,
}

enum Walked {
    OverBudget,
    Kind(Option<Kind>),
}

struct Walk {
    base: PathBuf,
    listed: HashMap<String, Option<HashMap<String, Kind>>>,
    budget: usize,
}

impl Walk {
    fn new(base: &str, budget: usize) -> Walk {
        Walk { base: PathBuf::from(base), listed: HashMap::new(), budget }
    }

    fn listing(&mut self, dir: &str) -> Option<Option<&HashMap<String, Kind>>> {
        if !self.listed.contains_key(dir) {
            if self.listed.len() >= self.budget {
                return None;
            }
            let path = if dir.is_empty() { self.base.clone() } else { self.base.join(dir) };
            let entries = std::fs::read_dir(&path).ok().map(|entries| {
                entries
                    .flatten()
                    .map(|entry| {
                        let kind = match entry.file_type() {
                            Ok(kind) if kind.is_dir() => Kind::Dir,
                            Ok(kind) if kind.is_file() => Kind::File,
                            _ => Kind::Other,
                        };
                        (entry.file_name().to_string_lossy().into_owned(), kind)
                    })
                    .collect()
            });
            self.listed.insert(dir.to_string(), entries);
        }
        Some(self.listed.get(dir).and_then(Option::as_ref))
    }

    fn kind_of(&mut self, path: &str) -> Walked {
        let parts: Vec<&str> = if path.is_empty() { Vec::new() } else { path.split('/').collect() };
        let mut dir = String::new();
        for (index, part) in parts.iter().enumerate() {
            let Some(listing) = self.listing(&dir) else { return Walked::OverBudget };
            let kind = listing.and_then(|entries| entries.get(*part).copied());
            if index == parts.len() - 1 {
                return Walked::Kind(kind);
            }
            if kind != Some(Kind::Dir) {
                return Walked::Kind(None);
            }
            dir = if dir.is_empty() { part.to_string() } else { format!("{dir}/{part}") };
        }
        Walked::Kind(Some(Kind::Dir))
    }
}

enum Stamp {
    OverBudget,
    Mtime(Option<f64>),
}

fn mtime_ms(path: &Path) -> Option<f64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_secs_f64() * 1000.0)
}

fn stamp(walk: &mut Walk, path: &str) -> Stamp {
    let dir = path.ends_with('/');
    let trimmed = if dir { &path[..path.len() - 1] } else { path };
    match walk.kind_of(trimmed) {
        Walked::OverBudget => Stamp::OverBudget,
        Walked::Kind(kind) if kind == Some(if dir { Kind::Dir } else { Kind::File }) => {
            Stamp::Mtime(mtime_ms(&walk.base.join(trimmed)))
        }
        Walked::Kind(_) => Stamp::Mtime(None),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Era {
    Unlisted,
    PreSession,
    Session,
}

struct Fetch<'a> {
    source: &'a DiffSource,
    mode: Mode,
    session_start_ms: f64,
    baseline: Option<&'a HashSet<String>>,
    stamps: Walk,
}

impl Fetch<'_> {
    fn run(&self, args: &[&str]) -> Run {
        git(Some(&self.source.repository), &self.source.cwd, args)
    }

    fn in_baseline(&self, path: &str) -> bool {
        self.baseline.is_none_or(|baseline| baseline.contains(path))
    }

    fn eras(&mut self, paths: &[String]) -> HashMap<String, Era> {
        paths
            .iter()
            .map(|path| {
                let era = match stamp(&mut self.stamps, path) {
                    Stamp::OverBudget => Era::Unlisted,
                    Stamp::Mtime(mtime) if mtime.unwrap_or(f64::INFINITY) < self.session_start_ms => Era::PreSession,
                    Stamp::Mtime(_) => Era::Session,
                };
                (path.clone(), era)
            })
            .collect()
    }
}

enum BranchBase {
    MergeBase { merge_base: String, base_branch: String },
    HeadIsBase { base_branch: String },
    None,
    Error,
}

fn current_branch(fetch: &Fetch) -> String {
    let run = fetch.run(&[NO_LOCKS, "rev-parse", "--abbrev-ref", "HEAD"]);
    let name = run.stdout.trim();
    if run.code == 0 && !name.is_empty() { name.to_string() } else { "HEAD".to_string() }
}

const CONVENTIONAL_DEFAULT_BRANCHES: [&str; 2] = ["main", "master"];

fn default_branch(fetch: &Fetch) -> String {
    let has_remote = |name: &str| {
        fetch.run(&[NO_LOCKS, "show-ref", "--verify", "--quiet", &format!("refs/remotes/origin/{name}")]).code == 0
    };
    let head = fetch.run(&[NO_LOCKS, "symbolic-ref", "--short", "refs/remotes/origin/HEAD"]);
    let named = if head.code == 0 {
        let trimmed = head.stdout.trim();
        trimmed.strip_prefix("origin/").unwrap_or(trimmed).to_string()
    } else {
        String::new()
    };
    if !named.is_empty() && has_remote(&named) {
        return named;
    }
    CONVENTIONAL_DEFAULT_BRANCHES
        .into_iter()
        .find(|name| has_remote(name))
        .unwrap_or("main")
        .to_string()
}

fn is_object_name(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn branch_base(fetch: &Fetch) -> BranchBase {
    let head = current_branch(fetch);
    let base = default_branch(fetch);
    if head == "HEAD" || base.starts_with('-') {
        return BranchBase::None;
    }
    if head == base {
        return BranchBase::HeadIsBase { base_branch: base };
    }
    let runs = [
        fetch.run(&[NO_LOCKS, "merge-base", "HEAD", &format!("origin/{base}")]),
        fetch.run(&[NO_LOCKS, "merge-base", "HEAD", &base]),
    ];
    let candidates: Vec<String> = runs
        .iter()
        .filter(|run| run.code == 0)
        .map(|run| run.stdout.trim().to_string())
        .filter(|name| is_object_name(name))
        .collect();
    let no_common_ancestor = runs.iter().any(|run| run.code == 1);
    let Some(first) = candidates.first().cloned() else {
        if no_common_ancestor {
            return BranchBase::None;
        }
        for name in [format!("refs/remotes/origin/{base}"), format!("refs/heads/{base}")] {
            let code = fetch.run(&[NO_LOCKS, "show-ref", "--verify", "--quiet", &name]).code;
            if code == 0 || code == -1 {
                return BranchBase::Error;
            }
        }
        return BranchBase::None;
    };
    let chosen = match candidates.get(1) {
        Some(second)
            if *second != first
                && fetch.run(&[NO_LOCKS, "merge-base", "--is-ancestor", &first, second]).code == 0 =>
        {
            second.clone()
        }
        _ => first,
    };
    let head_commit = fetch.run(&[NO_LOCKS, "rev-parse", "HEAD"]);
    if head_commit.code != 0 {
        return BranchBase::Error;
    }
    if head_commit.stdout.trim() == chosen {
        BranchBase::HeadIsBase { base_branch: base }
    } else {
        BranchBase::MergeBase { merge_base: chosen, base_branch: base }
    }
}

fn hunk_header(line: &str) -> Option<(i64, i64)> {
    let rest = line.strip_prefix("@@ -")?;
    let digits = |text: &str| -> Option<(i64, usize)> {
        let end = text.bytes().position(|byte| !byte.is_ascii_digit()).unwrap_or(text.len());
        (end > 0).then(|| (text[..end].parse().unwrap_or(i64::MAX), end))
    };
    let skip_count = |text: &str| -> usize {
        match text.strip_prefix(',') {
            Some(after) => {
                let end = after.bytes().position(|byte| !byte.is_ascii_digit()).unwrap_or(after.len());
                if end > 0 { end + 1 } else { 0 }
            }
            None => 0,
        }
    };
    let (old, used) = digits(rest)?;
    let rest = &rest[used..];
    let rest = &rest[skip_count(rest)..];
    let rest = rest.strip_prefix(" +")?;
    let (new, used) = digits(rest)?;
    let rest = &rest[used..];
    let rest = &rest[skip_count(rest)..];
    rest.starts_with(" @@").then_some((old, new))
}

pub fn is_diff_line(line: &str) -> bool {
    line.starts_with('+') || line.starts_with('-') || line.starts_with(' ')
}

pub fn capped(hunks: Vec<Hunk>) -> (Vec<Hunk>, bool) {
    let mut room = LINE_LIMIT;
    let mut total = 0;
    let hunks = hunks
        .into_iter()
        .map(|hunk| {
            total += hunk.lines.len();
            let kept: Vec<String> = hunk.lines.into_iter().take(room).collect();
            room -= kept.len();
            Hunk { lines: kept, ..hunk }
        })
        .collect();
    (hunks, total > LINE_LIMIT)
}

fn parse_patch(text: &str) -> Body {
    if text.len() > LARGE_PATCH {
        return Body { hunks: Vec::new(), is_truncated: false, is_large: true };
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let starts: Vec<(usize, (i64, i64))> =
        lines.iter().enumerate().filter_map(|(index, line)| hunk_header(line).map(|header| (index, header))).collect();
    let hunks = starts
        .iter()
        .enumerate()
        .map(|(n, &(start, (old_start, new_start)))| {
            let end = starts.get(n + 1).map_or(lines.len(), |next| next.0);
            Hunk {
                old_start,
                new_start,
                lines: lines[start + 1..end].iter().filter(|line| is_diff_line(line)).map(|line| line.to_string()).collect(),
            }
        })
        .collect();
    let (hunks, is_truncated) = capped(hunks);
    Body { hunks, is_truncated, is_large: false }
}

fn split_patches(output: &str, paths: &[&str]) -> HashMap<String, Body> {
    let fields: Vec<&str> = output.split('\0').collect();
    let Some(start) = fields.iter().enumerate().position(|(index, field)| index % 2 == 0 && !field.starts_with(':')) else {
        return HashMap::new();
    };
    let named: Vec<&str> = fields[..start]
        .iter()
        .enumerate()
        .filter(|(index, _)| index % 2 == 1 && !fields[index - 1].ends_with(" U"))
        .map(|(_, field)| *field)
        .collect();
    let skip = usize::from(fields[start].is_empty());
    let patch = fields[start + skip..].join("\0");
    let lines: Vec<&str> = patch.split('\n').collect();
    let headers: Vec<usize> = lines.iter().enumerate().filter(|(_, line)| line.starts_with(FILE_HEADER_START)).map(|(index, _)| index).collect();
    let starts: Vec<usize> = headers
        .iter()
        .enumerate()
        .filter(|(n, &index)| *n == 0 || lines[index] != lines[headers[n - 1]])
        .map(|(_, &index)| index)
        .collect();
    let whole = complete(output, '\n');
    struct Piece {
        path: String,
        is_named: bool,
        text: String,
    }
    let pieces: Vec<Piece> = starts
        .iter()
        .enumerate()
        .filter_map(|(n, &at)| {
            let end = starts.get(n + 1).copied();
            let path = named.get(n).copied().unwrap_or("").to_string();
            let last = end.is_none();
            let text = lines[at..end.unwrap_or(lines.len())].join("\n") + if last { "" } else { "\n" };
            let is_cut = last && !whole;
            let header = lines[at];
            let is_named = header.starts_with(&format!("{FILE_HEADER_START}\"")) || header == format!("{FILE_HEADER_START}a/{path} b/{path}");
            (!is_cut || text.len() > LARGE_PATCH).then_some(Piece { path, is_named, text })
        })
        .collect();
    let consistent = starts.len() <= named.len()
        && (starts.len() == named.len() || starts.is_empty() || !whole)
        && pieces.iter().all(|piece| piece.is_named);
    if !consistent {
        return HashMap::new();
    }
    let bodies: HashMap<String, Body> = pieces.into_iter().map(|piece| (piece.path, parse_patch(&piece.text))).collect();
    let lost: &[&str] = if whole { &[] } else { named.get(bodies.len()..).unwrap_or(&[]) };
    paths
        .iter()
        .filter(|path| !lost.contains(path))
        .map(|path| (path.to_string(), bodies.get(*path).cloned().unwrap_or_else(empty_body)))
        .collect()
}

fn numstat(output: &str, limit: usize) -> (Stats, Vec<FileStat>) {
    let mut stats = Stats::default();
    let mut files = Vec::new();
    let fields: Vec<&str> = output.split('\0').collect();
    let mut at = 0;
    let mut raw: Vec<(&str, &'static str)> = Vec::new();
    while let Some(field) = fields.get(at).filter(|field| field.starts_with(':')) {
        let letter = field.rsplit(' ').next().and_then(|token| token.chars().next());
        let status = match letter {
            Some('A') => "added",
            Some('D') => "removed",
            Some('R') => "renamed",
            Some('C') => "copied",
            _ => "modified",
        };
        let paths = if matches!(letter, Some('R' | 'C')) { 2 } else { 1 };
        raw.push((fields.get(at + paths).copied().unwrap_or(""), status));
        at += 1 + paths;
    }
    let mut listed = Vec::new();
    while at < fields.len() {
        let parts: Vec<&str> = fields[at].split('\t').collect();
        let rest = parts.get(2..).map(|rest| rest.join("\t"));
        let renamed = parts.len() == 3 && rest.as_deref() == Some("");
        let renamed_from = renamed.then(|| fields.get(at + 1).map(|field| field.to_string())).flatten();
        let path = if renamed { fields.get(at + 2).copied().unwrap_or("").to_string() } else { rest.unwrap_or_default() };
        at += if renamed { 3 } else { 1 };
        let (Some(added), Some(removed)) = (parts.first(), parts.get(1)) else { continue };
        if path.is_empty() {
            continue;
        }
        listed.push((path, renamed_from, *added, *removed));
    }
    let aligned = raw.len() == listed.len();
    for (index, (path, renamed_from, added, removed)) in listed.into_iter().enumerate() {
        let status = if aligned {
            raw.get(index).map(|(_, status)| *status)
        } else {
            raw.iter().find(|(key, _)| *key == path).map(|(_, status)| *status)
        };
        let is_binary = added == "-" || removed == "-";
        let number = |text: &str| if is_binary { 0 } else { text.parse::<u64>().unwrap_or(0) };
        let (added, removed) = (number(added), number(removed));
        stats.files_count += 1;
        stats.lines_added += added;
        stats.lines_removed += removed;
        if files.len() < limit {
            files.push(FileStat { path, renamed_from, added, removed, is_binary, is_untracked: false, is_pre_session: false, status });
        }
    }
    (stats, files)
}

static SHORTSTAT: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"(\d+) files? changed(?:, (\d+) insertions?\(\+\))?(?:, (\d+) deletions?\(-\))?").unwrap()
});

fn shortstat(output: &str) -> Option<Stats> {
    let pattern = &*SHORTSTAT;
    let captures = pattern.captures(output)?;
    let number = |index: usize| captures.get(index).map_or(0, |found| found.as_str().parse().unwrap_or(0));
    Some(Stats { files_count: number(1), lines_added: number(2), lines_removed: number(3) })
}

fn changed_files(fetch: &Fetch, base: &str) -> Option<(Stats, Vec<FileStat>)> {
    let short = fetch.run(&args(&DIFF_LEADING_ARGS, &[base, "--shortstat"]));
    if let Some(stats) = (short.code == 0).then(|| shortstat(&short.stdout)).flatten() {
        if stats.files_count > PER_FILE_LIMIT {
            return Some((stats, Vec::new()));
        }
    }
    let run = fetch.run(&args(&DIFF_LEADING_ARGS, &[base, "--numstat", "--raw", "-z"]));
    listed(&run).then(|| numstat(&run.stdout, LISTED_FILES))
}

fn status_baseline(repository: &Repository, cwd: &Path) -> Option<HashSet<String>> {
    let run = git(
        Some(repository),
        cwd,
        &[NO_LOCKS, "status", "--porcelain", "-z", "--untracked-files=all", "--no-renames", "--ignore-submodules=dirty"],
    );
    listed(&run).then(|| {
        run.stdout.split('\0').filter(|entry| !entry.is_empty()).map(|entry| entry.get(3..).unwrap_or("").to_string()).collect()
    })
}

#[derive(Clone, Copy, PartialEq)]
enum UntrackedScope {
    SessionOnly,
    WithPreSession,
}

fn untracked_files(fetch: &mut Fetch, slots: usize, scope: UntrackedScope) -> Option<Vec<FileStat>> {
    if slots == 0 {
        return Some(Vec::new());
    }
    let run = fetch.run(&[NO_LOCKS, "ls-files", "-z", "--others", "--exclude-standard", "--full-name"]);
    if !listed(&run) {
        return None;
    }
    let paths: Vec<String> = run.stdout.split('\0').filter(|path| !path.is_empty()).map(str::to_string).collect();
    let stamped: Vec<String> = paths.iter().take(STAMPED_UNTRACKED).cloned().collect();
    let eras = fetch.eras(&stamped);
    let marked: Vec<(String, bool)> = stamped
        .iter()
        .map(|path| {
            let era = eras.get(path).copied().unwrap_or(Era::Session);
            let pre = era == Era::Unlisted || (era == Era::PreSession && fetch.in_baseline(path));
            (path.clone(), pre)
        })
        .collect();
    let mut ordered: Vec<(String, bool)> = marked.iter().filter(|(_, pre)| !pre).cloned().collect();
    if scope == UntrackedScope::WithPreSession {
        ordered.extend(marked.iter().filter(|(_, pre)| *pre).cloned());
        ordered.extend(paths.iter().skip(STAMPED_UNTRACKED).map(|path| (path.clone(), true)));
    }
    Some(
        ordered
            .into_iter()
            .take(slots)
            .map(|(path, is_pre_session)| FileStat {
                path,
                renamed_from: None,
                added: 0,
                removed: 0,
                is_binary: false,
                is_untracked: true,
                is_pre_session,
                status: Some("added"),
            })
            .collect(),
    )
}

struct Listing {
    stats: Stats,
    files: Vec<FileStat>,
    is_untracked_withheld: bool,
}

fn with_untracked(fetch: &mut Fetch, stats: Stats, files: Vec<FileStat>, scope: UntrackedScope) -> Listing {
    if stats.files_count > PER_FILE_LIMIT {
        return Listing { stats, files, is_untracked_withheld: false };
    }
    match untracked_files(fetch, LISTED_FILES.saturating_sub(files.len()), scope) {
        None => Listing { stats, files, is_untracked_withheld: true },
        Some(untracked) => {
            let known: HashSet<&str> = files.iter().map(|file| file.path.as_str()).collect();
            let fresh: Vec<FileStat> = untracked.into_iter().filter(|file| !known.contains(file.path.as_str())).collect();
            let stats = Stats { files_count: stats.files_count + fresh.len() as u64, ..stats };
            let mut files = files;
            files.extend(fresh);
            Listing { stats, files, is_untracked_withheld: false }
        }
    }
}

fn data(fetch: &Fetch, listing: Listing, source: Source, base_ref: &str, is_unborn: bool, stale_paths: Vec<String>) -> DiffData {
    DiffData {
        repository: fetch.source.repository.clone(),
        mode: fetch.mode,
        stats: listing.stats,
        files: listing.files,
        source,
        base_ref: base_ref.to_string(),
        is_unborn,
        stale_paths,
        is_untracked_withheld: listing.is_untracked_withheld,
    }
}

fn unborn(fetch: &mut Fetch) -> Outcome {
    let head = fetch.run(&[NO_LOCKS, "rev-parse", "--verify", "--quiet", "HEAD"]);
    if head.code != 1 {
        return Outcome::Unavailable;
    }
    let Some((staged_stats, staged)) = changed_files(fetch, "--cached") else { return Outcome::Unavailable };
    let worktree = if staged.is_empty() {
        Some((Stats::default(), Vec::new()))
    } else {
        let run = fetch.run(&args(&DIFF_LEADING_ARGS, &["--numstat", "--raw", "-z"]));
        listed(&run).then(|| numstat(&run.stdout, usize::MAX))
    };
    let Some((_, worktree)) = worktree else { return Outcome::Unavailable };
    let by_path: HashMap<&str, &FileStat> = worktree.iter().map(|file| (file.path.as_str(), file)).collect();
    let merged: Vec<FileStat> = staged
        .iter()
        .map(|file| match by_path.get(file.path.as_str()) {
            None => file.clone(),
            Some(changed) => {
                let is_binary = file.is_binary || changed.is_binary;
                let added = if is_binary { 0 } else { (file.added + changed.added).saturating_sub(changed.removed) };
                // A staged file since deleted from the work tree is
                // `removed` (`...l.status==="removed"&&{status:"removed"}`).
                let status = if changed.status == Some("removed") { Some("removed") } else { file.status };
                FileStat { added, removed: 0, is_binary, status, ..file.clone() }
            }
        })
        .collect();
    let lines_added = (staged_stats.lines_added + merged.iter().map(|file| file.added).sum::<u64>())
        .saturating_sub(staged.iter().map(|file| file.added).sum::<u64>());
    let stats = Stats { lines_added, ..staged_stats };
    let listing = with_untracked(fetch, stats, merged, UntrackedScope::SessionOnly);
    let stale = worktree.into_iter().map(|file| file.path).collect();
    Outcome::Data(data(fetch, listing, Source::WorkingTree { base: "HEAD".into() }, "--cached", true, stale))
}

fn branch_diff(fetch: &mut Fetch) -> Outcome {
    let base = branch_base(fetch);
    let (source, base_ref, merge_base) = match base {
        BranchBase::Error => return unborn(fetch),
        BranchBase::MergeBase { merge_base, base_branch } => (Source::Branch { base_branch }, merge_base, true),
        BranchBase::HeadIsBase { base_branch } => (Source::Branch { base_branch }, "HEAD".to_string(), false),
        BranchBase::None => (Source::WorkingTree { base: "HEAD".into() }, "HEAD".to_string(), false),
    };
    let Some((stats, files)) = changed_files(fetch, &base_ref) else {
        return if merge_base { Outcome::Unavailable } else { unborn(fetch) };
    };
    let listing = with_untracked(fetch, stats, files, UntrackedScope::SessionOnly);
    Outcome::Data(data(fetch, listing, source, &base_ref, false, Vec::new()))
}

fn head_diff(fetch: &mut Fetch) -> Outcome {
    let Some((stats, files)) = changed_files(fetch, "HEAD") else { return unborn(fetch) };
    let session = fetch.mode == Mode::Session;
    let files = if session {
        let paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
        let eras = fetch.eras(&paths);
        files
            .into_iter()
            .map(|file| {
                let pre = eras.get(&file.path) == Some(&Era::PreSession) && fetch.in_baseline(&file.path);
                FileStat { is_pre_session: pre, ..file }
            })
            .collect()
    } else {
        files
    };
    let scope = if session { UntrackedScope::WithPreSession } else { UntrackedScope::SessionOnly };
    let listing = with_untracked(fetch, stats, files, scope);
    Outcome::Data(data(fetch, listing, Source::WorkingTree { base: "HEAD".into() }, "HEAD", false, Vec::new()))
}

fn operation_in_progress(git_dir: &str) -> bool {
    let kinds = |dir: &Path| -> Option<HashMap<String, Kind>> {
        let mut walk = Walk::new(&dir.to_string_lossy(), 1);
        walk.listing("").and_then(|listing| listing.cloned())
    };
    let Some(top) = kinds(Path::new(git_dir)) else { return false };
    let is = |name: &str, kind: Kind| top.get(name) == Some(&kind);
    let rebase_head = is("REBASE_HEAD", Kind::File);
    let applying = rebase_head && is("rebase-apply", Kind::Dir);
    let rebasing = applying
        && kinds(&Path::new(git_dir).join("rebase-apply")).is_some_and(|apply| apply.get("rebasing") == Some(&Kind::File));
    (rebase_head && (is("rebase-merge", Kind::Dir) || rebasing))
        || ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"].into_iter().any(|name| is(name, Kind::File))
}

static REF_NAME: LazyLock<regex::Regex> =
    LazyLock::new(|| regex::Regex::new(r"^refs(?:/[A-Za-z0-9_@+-][A-Za-z0-9._@+-]*)+$").unwrap());

fn is_ref_name(name: &str) -> bool {
    let pattern = &*REF_NAME;
    pattern.is_match(name) && !name.contains("..") && !name.split('/').any(|part| part.ends_with(".lock"))
}

pub struct DiffSource {
    pub repository: Repository,
    cwd: PathBuf,
    baseline: Mutex<Option<Option<HashSet<String>>>>,
}

impl DiffSource {
    pub fn resolve(cwd: &Path) -> Result<Option<DiffSource>, ()> {
        Ok(repository_of(cwd)?.map(|repository| DiffSource {
            repository,
            cwd: cwd.to_path_buf(),
            baseline: Mutex::new(None),
        }))
    }

    pub fn fetch_diff(&self, mode: Mode, session_start_ms: f64) -> Outcome {
        let baseline = {
            let mut slot = self.baseline.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.get_or_insert_with(|| status_baseline(&self.repository, &self.cwd)).clone()
        };
        if operation_in_progress(&self.repository.git_dir) {
            return Outcome::Unavailable;
        }
        let mut fetch = Fetch {
            source: self,
            mode,
            session_start_ms,
            baseline: baseline.as_ref(),
            stamps: Walk::new(&self.repository.toplevel, WALK_BUDGET),
        };
        if mode == Mode::Branch { branch_diff(&mut fetch) } else { head_diff(&mut fetch) }
    }

    pub fn fetch_hunks(&self, data: &DiffData, files: &[FileStat]) -> Bodies {
        let fetchable = |file: &&FileStat| {
            !file.is_untracked && !file.is_binary && file.renamed_from.is_none() && !data.stale_paths.contains(&file.path)
        };
        let (wanted, rest): (Vec<&FileStat>, Vec<&FileStat>) = files.iter().partition(fetchable);
        let mut out: Bodies = rest.iter().map(|file| (file.path.clone(), Some(empty_body()))).collect();
        if wanted.is_empty() {
            return out;
        }
        let mut used = 0;
        let named: Vec<&str> = wanted
            .iter()
            .enumerate()
            .filter(|(index, file)| {
                used += file.path.chars().count();
                *index == 0 || used <= PATHSPEC_BUDGET
            })
            .map(|(_, file)| file.path.as_str())
            .collect();
        let mut call = vec!["--literal-pathspecs"];
        call.extend_from_slice(&DIFF_LEADING_ARGS);
        call.extend_from_slice(&PATCH_ARGS);
        call.push(&data.base_ref);
        call.push("--");
        call.extend_from_slice(&named);
        let run = git(Some(&self.repository), &self.cwd, &call);
        let found = if run.code == 0 { split_patches(&run.stdout, &named) } else { HashMap::new() };
        let last_tracked = data.files.iter().filter(|file| !file.is_untracked).next_back().map(|file| file.path.as_str());
        let missing: Vec<FileStat> = wanted.iter().filter(|file| !found.contains_key(&file.path)).map(|file| (*file).clone()).collect();
        for file in &wanted {
            if let Some(body) = found.get(&file.path) {
                let body = if last_tracked == Some(file.path.as_str()) { body.clone() } else { trailing_blank(body.clone()) };
                out.insert(file.path.clone(), Some(body));
            }
        }
        if found.is_empty() {
            out.extend(missing.into_iter().map(|file| (file.path, None)));
        } else {
            out.extend(self.fetch_hunks(data, &missing));
        }
        out
    }

    pub fn head_key(&self) -> String {
        let repository = &self.repository;
        let commit = || {
            let run = git(Some(repository), &self.cwd, &[NO_LOCKS, "rev-parse", "--verify", "--quiet", "HEAD"]);
            format!("rev:{}", if run.code == 0 { run.stdout.trim() } else { "" })
        };
        let mut own = Walk::new(&repository.git_dir, WALK_BUDGET);
        let mut common = (repository.common_dir != repository.git_dir).then(|| Walk::new(&repository.common_dir, WALK_BUDGET));
        if !matches!(own.kind_of("HEAD"), Walked::Kind(Some(Kind::File))) {
            return commit();
        }
        let head = std::fs::read_to_string(Path::new(&repository.git_dir).join("HEAD")).unwrap_or_default();
        let target = head.strip_prefix("ref: ").map(|rest| rest.trim().to_string()).unwrap_or_default();
        let is_symbolic = !target.is_empty();
        let bad_ref = is_symbolic && !is_ref_name(&target);
        let shown = |found: Stamp| match found {
            Stamp::OverBudget => "over-budget".to_string(),
            Stamp::Mtime(Some(mtime)) => mtime.to_string(),
            Stamp::Mtime(None) => String::new(),
        };
        let log = if bad_ref { Some(stamp(&mut own, "logs/HEAD")) } else { None };
        if bad_ref && !matches!(log, Some(Stamp::Mtime(Some(_)))) {
            return commit();
        }
        let head_stamp = shown(stamp(&mut own, "HEAD"));
        let common_walk = common.as_mut().unwrap_or(&mut own);
        let ref_stamp = if is_symbolic && !bad_ref { shown(stamp(common_walk, &target)) } else { log.map(shown).unwrap_or_default() };
        let packed = shown(stamp(common_walk, "packed-refs"));
        [head, head_stamp, ref_stamp, packed].join("|")
    }
}

fn trailing_blank(body: Body) -> Body {
    if body.is_truncated {
        return body;
    }
    let mut body = body;
    if let Some(last) = body.hunks.last_mut() {
        last.lines.push(" ".to_string());
    }
    body
}

const GENERATED_DIRECTORIES: [&str; 22] = [
    "/dist/", "/build/", "/out/", "/output/", "/node_modules/", "/vendor/", "/vendored/", "/third_party/",
    "/third-party/", "/external/", "/.next/", "/.nuxt/", "/.svelte-kit/", "/coverage/", "/__pycache__/", "/.tox/",
    "/venv/", "/.venv/", "/target/release/", "/target/debug/", ".generated/", "/__snapshots__/",
];
const GENERATED_FILENAMES: [&str; 12] = [
    "package-lock.json", "yarn.lock", "pnpm-lock.yaml", "bun.lockb", "bun.lock", "composer.lock", "gemfile.lock",
    "cargo.lock", "poetry.lock", "pipfile.lock", "shrinkwrap.json", "npm-shrinkwrap.json",
];
const GENERATED_SUFFIXES: [&str; 9] =
    [".lock", ".min.js", ".min.css", ".min.html", ".bundle.js", ".bundle.css", ".generated.ts", ".generated.js", ".d.ts"];
const TEST_DIRECTORIES: [&str; 10] = [
    "/test/", "/tests/", "/spec/", "/specs/", "/__tests__/", "/__mocks__/", "/__snapshots__/", "/__fixtures__/",
    "/fixtures/", "/testdata/",
];

static GENERATED_PATTERNS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    [
        r"(?i)\.min\.[a-z]+$", r"(?i)-min\.[a-z]+$", r"(?i)\.bundle\.[a-z]+$", r"(?i)\.generated\.[a-z]+$",
        r"(?i)\.gen\.[a-z]+$", r"(?i)\.auto\.[a-z]+$", r"(?i)_generated\.[a-z]+$", r"(?i)_gen\.[a-z]+$",
        r"(?i)\.pb\.(?:go|js|ts|py|rb)$", r"(?i)_pb2?\.py$", r"(?i)\.pb\.h$", r"(?i)\.grpc\.[a-z]+$",
        r"(?i)\.swagger\.[a-z]+$", r"(?i)\.openapi\.[a-z]+$", r"(?i)\.snap$",
    ]
    .into_iter()
    .map(|pattern| regex::Regex::new(pattern).unwrap())
    .collect()
});

static TEST_PATTERNS: LazyLock<Vec<regex::Regex>> = LazyLock::new(|| {
    [r"(?i)\.test\.[a-z]+$", r"(?i)\.spec\.[a-z]+$", r"(?i)_test\.[a-z]+$", r"(?i)_spec\.[a-z]+$", r"(?i)\.snap$"]
        .into_iter()
        .map(|pattern| regex::Regex::new(pattern).unwrap())
        .collect()
});

fn base_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn rooted(path: &str) -> String {
    format!("/{}", path.trim_start_matches('/'))
}

pub fn is_noise(path: &str) -> bool {
    let name = base_name(path);
    let lower = name.to_lowercase();
    let full = rooted(path);
    let test = TEST_DIRECTORIES.iter().any(|dir| full.contains(dir)) || TEST_PATTERNS.iter().any(|pattern| pattern.is_match(name));
    let generated = GENERATED_FILENAMES.contains(&lower.as_str())
        || GENERATED_SUFFIXES.iter().any(|suffix| lower.ends_with(suffix))
        || GENERATED_DIRECTORIES.iter().any(|dir| full.contains(dir))
        || GENERATED_PATTERNS.iter().any(|pattern| pattern.is_match(&lower));
    test || generated
}

fn rename_label(from: &str, to: &str) -> String {
    let (a, b): (Vec<char>, Vec<char>) = (from.chars().collect(), to.chars().collect());
    let mut prefix = 0;
    for index in 0..a.len().min(b.len()) {
        if a[index] != b[index] {
            break;
        }
        if a[index] == '/' {
            prefix = index + 1;
        }
    }
    let floor = prefix.saturating_sub(usize::from(prefix > 0));
    let mut suffix = 0;
    let mut back = 1;
    while a.len() >= floor + back && b.len() >= floor + back {
        let ch = a[a.len() - back];
        if ch != b[b.len() - back] {
            break;
        }
        if ch == '/' {
            suffix = back;
        }
        back += 1;
    }
    let middle = |chars: &[char]| -> String { chars[prefix..chars.len().saturating_sub(suffix).max(prefix)].iter().collect() };
    let joined = format!("{} => {}", middle(&a), middle(&b));
    if prefix + suffix > 0 {
        let head: String = a[..prefix].iter().collect();
        let tail: String = a[a.len() - suffix..].iter().collect();
        format!("{head}{{{joined}}}{tail}")
    } else {
        joined
    }
}

pub fn display_path(file: &FileStat) -> String {
    match &file.renamed_from {
        None => file.path.clone(),
        Some(from) => rename_label(from, &file.path),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hunk_headers_read_both_starts() {
        assert_eq!(hunk_header("@@ -12,3 +14,5 @@ fn main"), Some((12, 14)));
        assert_eq!(hunk_header("@@ -1 +1 @@"), Some((1, 1)));
        assert_eq!(hunk_header("@@ -1,2 +1,2"), None);
    }

    #[test]
    fn numstat_reads_renames_and_binaries() {
        let output = "3\t1\tsrc/a.rs\0-\t-\timg.png\0" .to_string() + "2\t0\t\0old.rs\0new.rs\0";
        let (stats, files) = numstat(&output, 50);
        assert_eq!(stats, Stats { files_count: 3, lines_added: 5, lines_removed: 1 });
        assert!(files[1].is_binary);
        assert_eq!(files[2].renamed_from.as_deref(), Some("old.rs"));
        assert_eq!(files[2].path, "new.rs");
    }

    #[test]
    fn raw_records_give_each_file_its_status() {
        let output = concat!(
            ":000000 100644 0000000 8ba3a16 A\0added.txt\0",
            ":100644 100644 587be6b 587be6b R100\0d/old.txt\0d/new.txt\0",
            ":100644 000000 422c2b7 0000000 D\0one.txt\0",
            "1\t0\tadded.txt\0", "0\t0\t\0d/old.txt\0d/new.txt\0", "0\t2\tone.txt\0",
        );
        let (_, files) = numstat(output, 50);
        let statuses: Vec<_> = files.iter().map(|file| (file.path.as_str(), file.status)).collect();
        assert_eq!(statuses, [("added.txt", Some("added")), ("d/new.txt", Some("renamed")), ("one.txt", Some("removed"))]);
    }

    #[test]
    fn patches_split_per_named_file() {
        let output = ":100644 100644 aaa bbb M\0a.rs\0:100644 100644 ccc ddd M\0b.rs\0\0diff --git a/a.rs b/a.rs\nindex aaa..bbb 100644\n--- a/a.rs\n+++ b/a.rs\n@@ -1,2 +1,2 @@\n-x\n+y\n z\ndiff --git a/b.rs b/b.rs\n--- a/b.rs\n+++ b/b.rs\n@@ -3 +3 @@\n-p\n+q\n";
        let bodies = split_patches(output, &["a.rs", "b.rs"]);
        assert_eq!(bodies["a.rs"].hunks[0].lines, vec!["-x", "+y", " z"]);
        assert_eq!(bodies["b.rs"].hunks[0].old_start, 3);
    }

    #[test]
    fn noise_covers_tests_and_lockfiles() {
        assert!(is_noise("Cargo.lock"));
        assert!(is_noise("src/__tests__/a.ts"));
        assert!(is_noise("web/app.test.tsx"));
        assert!(!is_noise("src/main.rs"));
    }

    #[test]
    fn renames_share_their_common_parts() {
        assert_eq!(rename_label("src/old/a.rs", "src/new/a.rs"), "src/{old => new}/a.rs");
        assert_eq!(rename_label("a.rs", "b.rs"), "a.rs => b.rs");
    }
}
