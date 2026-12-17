use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::credential::{named_like_credentials, spellings};
use super::git::{self, GitOut, Layout};
use super::stage::{Entry, Scratch};

const GITLINK: &str = "160000";
const SYMLINK: &str = "120000";
const FILE_MODES: [&str; 2] = ["100644", "100755"];
const HASH_CAP: u64 = 1_048_576;
const STASH_IDENTITY: [(&str, &str); 4] = [
    ("GIT_AUTHOR_NAME", "git stash"),
    ("GIT_AUTHOR_EMAIL", "git@stash"),
    ("GIT_COMMITTER_NAME", "git stash"),
    ("GIT_COMMITTER_EMAIL", "git@stash"),
];
const LISTED: usize = 10;
const NAME_SHOWN: usize = 120;
const DETAIL_SHOWN: usize = 300;
const UNKNOWN_OPTION: i32 = 129;
const LITERAL_PATHSPECS: [(&str, &str); 4] =
    [("GIT_LITERAL_PATHSPECS", "1"), ("GIT_GLOB_PATHSPECS", "0"), ("GIT_NOGLOB_PATHSPECS", "0"), ("GIT_ICASE_PATHSPECS", "0")];
const BATCH_BYTES: usize = 16_384;
const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
const T9E: &str = "HEAD's commit or its .gitattributes could not be read to be verified";
const BUILT_TREES_UNREADABLE: &str = "the trees just built could not be read back as what their ids name";

pub(crate) enum Capture {
    None { left_out: Vec<String> },
    Created { commit: String, left_out: Vec<String>, deleted_here: Vec<String> },
    Stopped { message: String, reason: &'static str },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Why {
    Forged,
    Added,
    Changed,
    Resurrected,
    Filtered,
    Hardlinked,
    Unstable,
    SameBytes,
}

struct Kept {
    path: String,
    why: Why,
}

struct Fail {
    step: &'static str,
    detail: String,
    said: Option<&'static str>,
}

enum Stop {
    Failed(Fail),
    Refused(Vec<Kept>),
}

fn fail(step: &'static str, detail: &str, out: Option<&GitOut>) -> Stop {
    let said = out.and_then(|out| {
        let text = out.withheld_stderr.lines().next().unwrap_or("").trim().to_string();
        let missing = regex::Regex::new(r"invalid object \d+ [0-9a-f]+ for|could not fetch [0-9a-f]+ from promisor remote|lazy fetching disabled|missing blob")
            .expect("static regex");
        let unmerged = regex::Regex::new(r"(?i)needs merge|you need to resolve your current index first|unmerged").expect("static regex");
        if missing.is_match(&text) {
            Some("object_missing")
        } else if unmerged.is_match(&text) {
            Some("unmerged")
        } else if text.contains("index.lock") {
            Some("index_locked")
        } else {
            None
        }
    });
    Stop::Failed(Fail { step, detail: detail.lines().next().unwrap_or("").trim().to_string(), said })
}

fn git_fail(step: &'static str, out: &GitOut) -> Stop {
    let detail = if out.stderr.is_empty() { out.text() } else { out.stderr.clone() };
    fail(step, &detail, Some(out))
}

fn rewritten(detail: &str) -> Stop {
    fail("rewritten", detail, None)
}

#[derive(Clone)]
struct Change {
    path: String,
    status: char,
    old_mode: String,
    new_mode: String,
    old_id: String,
    new_id: String,
}

fn parse_raw(stdout: &[u8]) -> Option<Vec<Change>> {
    let text = String::from_utf8_lossy(stdout);
    let mut fields: Vec<&str> = text.split('\0').collect();
    if fields.pop() != Some("") || fields.len() % 2 != 0 {
        return if text.is_empty() { Some(Vec::new()) } else { None };
    }
    fields
        .chunks(2)
        .map(|pair| {
            let head = pair[0].strip_prefix(':')?;
            let parts: Vec<&str> = head.split(' ').collect();
            if parts.len() != 5 {
                return None;
            }
            Some(Change {
                path: pair[1].to_string(),
                old_mode: parts[0].to_string(),
                new_mode: parts[1].to_string(),
                old_id: parts[2].to_string(),
                new_id: parts[3].to_string(),
                status: parts[4].chars().next()?,
            })
        })
        .collect()
}

fn batches(paths: &[String]) -> Vec<Vec<String>> {
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut bytes = 0usize;
    for path in paths {
        let size = path.len() + 1;
        match out.last_mut() {
            Some(batch) if bytes + size <= BATCH_BYTES => {
                batch.push(path.clone());
                bytes += size;
            }
            _ => {
                out.push(vec![path.clone()]);
                bytes = size;
            }
        }
    }
    out
}

fn literal_env() -> Vec<(&'static str, String)> {
    LITERAL_PATHSPECS.iter().map(|(name, value)| (*name, value.to_string())).collect()
}

fn uniq_strings(items: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items.into_iter().filter(|item| seen.insert(item.clone())).collect()
}

struct Tags {
    skip_worktree: HashSet<String>,
    unseen: HashSet<String>,
    absent: HashSet<String>,
}

enum View<'a> {
    Head(&'a Path),
    Live,
    TreeOnly(&'a Path),
}

struct Repo<'a> {
    layout: &'a Layout,
}

impl Repo<'_> {
    fn run(&self, args: &[&str], index: Option<&Path>, input: Option<&[u8]>) -> GitOut {
        self.run_env(args, index, input, &[])
    }

    fn run_env(&self, args: &[&str], index: Option<&Path>, input: Option<&[u8]>, extra: &[(&str, String)]) -> GitOut {
        let mut env: Vec<(&str, String)> = extra.to_vec();
        let mut full: Vec<&str> = Vec::new();
        if let Some(index) = index {
            env.push(("GIT_INDEX_FILE", index.to_string_lossy().into_owned()));
            full.extend(["-c", "core.splitIndex=false"]);
        }
        full.extend_from_slice(args);
        git::hardened(&self.layout.work_tree, Some(self.layout), &full, &env, input)
    }

    fn entries(&self, tree: &str, paths: &[String]) -> Result<HashMap<String, (String, String)>, Stop> {
        let mut found = HashMap::new();
        for batch in batches(paths) {
            let mut args: Vec<&str> = vec!["ls-tree", "-z", "--full-tree", tree, "--"];
            args.extend(batch.iter().map(String::as_str));
            let out = self.run_env(&args, None, None, &literal_env());
            if out.code != 0 {
                return Err(fail("cat-file", "HEAD's trees to the changed files could not be read back as what their ids name", Some(&out)));
            }
            for record in String::from_utf8_lossy(&out.stdout).split('\0').filter(|record| !record.is_empty()) {
                let Some((head, path)) = record.split_once('\t') else { continue };
                let parts: Vec<&str> = head.split(' ').collect();
                if parts.len() == 3 && parts[1] != "tree" {
                    found.insert(path.to_string(), (format!("{:0>6}", parts[0]), parts[2].to_string()));
                }
            }
        }
        Ok(found)
    }

    fn tree_changes(&self, from: &str, to: &str) -> Result<Vec<Change>, Stop> {
        if from == to {
            return Ok(Vec::new());
        }
        let out = self.run(&["diff-tree", "-r", "-z", "--no-renames", "--no-commit-id", from, to], None, None);
        if out.code != 0 {
            return Err(fail("cat-file", BUILT_TREES_UNREADABLE, Some(&out)));
        }
        parse_raw(&out.stdout).ok_or_else(|| fail("cat-file", BUILT_TREES_UNREADABLE, None))
    }

    fn write_tree(&self, index: Option<&Path>) -> Result<String, Stop> {
        let out = self.run(&["write-tree", "--ignore-cache-tree"], index, None);
        if out.code != 0 {
            return Err(git_fail("write-tree", &out));
        }
        Ok(out.text().trim().to_string())
    }

    fn stage_entries(&self, index: Option<&Path>, paths: Option<&[String]>) -> Option<HashMap<String, (String, String)>> {
        let mut found = HashMap::new();
        let groups: Vec<Vec<String>> = match paths {
            Some(paths) => batches(paths),
            None => vec![Vec::new()],
        };
        for group in groups {
            let mut args: Vec<&str> = vec!["ls-files", "-s", "-z"];
            if paths.is_some() {
                args.push("--");
                args.extend(group.iter().map(String::as_str));
            }
            let out = self.run_env(&args, index, None, &literal_env());
            if out.code != 0 {
                return None;
            }
            for record in String::from_utf8_lossy(&out.stdout).split('\0').filter(|record| !record.is_empty()) {
                let Some((head, path)) = record.split_once('\t') else { continue };
                let parts: Vec<&str> = head.split(' ').collect();
                if parts.len() == 3 && parts[2] == "0" {
                    found.insert(path.to_string(), (parts[0].to_string(), parts[1].to_lowercase()));
                }
            }
        }
        Some(found)
    }

    fn restore(&self, index: &Path, base_tree: &str, paths: &[String]) -> Result<(), Stop> {
        if paths.is_empty() {
            return Ok(());
        }
        let held = self.entries(base_tree, paths)?;
        let zero = format!("0 {}", "0".repeat(base_tree.len()));
        let input: String = paths
            .iter()
            .map(|path| match held.get(path) {
                Some((mode, id)) => format!("{mode} {id}\t{path}\0"),
                None => format!("{zero}\t{path}\0"),
            })
            .collect();
        let out = self.run(&["update-index", "-z", "--index-info"], Some(index), Some(input.as_bytes()));
        if out.code != 0 {
            return Err(git_fail("update-index", &out));
        }
        let ignored: Vec<&str> = paths
            .iter()
            .filter(|path| out.withheld_stderr.lines().any(|line| line == format!("Ignoring path {path}")))
            .map(String::as_str)
            .collect();
        if !ignored.is_empty() {
            return Err(fail("refused-name", &format!("git refuses a name it was asked to restore: {}", ignored[..ignored.len().min(3)].join(", ")), None));
        }
        let Some(now) = self.stage_entries(Some(index), Some(paths)) else {
            return Err(fail("ls-files", "could not list the index entries", None));
        };
        if paths.iter().any(|path| now.get(path) != held.get(path)) {
            return Err(fail("verify", "the entries just restored are not the ones the verified trees hold", None));
        }
        Ok(())
    }

    fn remove(&self, index: &Path, id_len: usize, paths: &[String]) -> Result<(), Stop> {
        if paths.is_empty() {
            return Ok(());
        }
        let input: String = paths.iter().map(|path| format!("0 {}\t{path}\0", "0".repeat(id_len))).collect();
        let out = self.run(&["update-index", "-z", "--index-info"], Some(index), Some(input.as_bytes()));
        if out.code != 0 {
            return Err(git_fail("update-index", &out));
        }
        Ok(())
    }

    fn tags(&self, index: Option<&Path>, paths: &[String]) -> Option<Tags> {
        let mut tags = Tags { skip_worktree: HashSet::new(), unseen: HashSet::new(), absent: HashSet::new() };
        let mut listed: HashSet<String> = HashSet::new();
        for batch in batches(paths) {
            let mut args: Vec<&str> = vec!["-c", "core.precomposeUnicode=false", "ls-files", "-z", "-v", "--"];
            args.extend(batch.iter().map(String::as_str));
            let out = self.run_env(&args, index, None, &literal_env());
            if out.code != 0 {
                return None;
            }
            for record in String::from_utf8_lossy(&out.stdout).split('\0') {
                let mut chars = record.chars();
                let (Some(tag), Some(' ')) = (chars.next(), chars.next()) else { continue };
                let path: String = chars.collect();
                if path.is_empty() {
                    continue;
                }
                if matches!(tag, 'S' | 's') {
                    tags.skip_worktree.insert(path.clone());
                    tags.unseen.insert(path.clone());
                } else if tag.is_lowercase() {
                    tags.unseen.insert(path.clone());
                }
                listed.insert(path);
            }
        }
        tags.absent = paths.iter().filter(|path| !listed.contains(*path)).cloned().collect();
        Some(tags)
    }

    fn listing(&self, index: Option<&Path>, excluded: &[String]) -> Result<Vec<u8>, Stop> {
        let mut spec: Vec<String> = Vec::new();
        if !excluded.is_empty() {
            spec.extend(["--".to_string(), ".".to_string()]);
            spec.extend(excluded.iter().map(|path| format!(":(exclude,literal){path}")));
        }
        let env = [("GIT_GLOB_PATHSPECS", "0".to_string()), ("GIT_ICASE_PATHSPECS", "0".to_string())];
        for sparse in [true, false] {
            let mut args: Vec<&str> = vec!["ls-files"];
            if sparse {
                args.push("--sparse");
            }
            args.extend(["-s", "-z"]);
            args.extend(spec.iter().map(String::as_str));
            let out = self.run_env(&args, index, None, &env);
            if out.code == 0 {
                return Ok(ring::digest::digest(&ring::digest::SHA256, &out.stdout).as_ref().to_vec());
            }
            if out.exit_code != Some(UNKNOWN_OPTION) || !sparse {
                return Err(git_fail("read-tree", &out));
            }
        }
        Err(fail("read-tree", "could not list the index", None))
    }

    fn governed(&self, paths: &[String], view: View, case_blind: bool) -> Result<BTreeSet<String>, Stop> {
        if paths.is_empty() {
            return Ok(BTreeSet::new());
        }
        let normalization_blind = cfg!(target_os = "macos");
        let spelled: HashMap<&str, Option<Vec<String>>> = paths.iter().map(|path| (path.as_str(), spellings(path))).collect();
        let names = |path: &str| -> Vec<String> {
            let others = spelled.get(path).cloned().flatten().unwrap_or_default();
            std::iter::once(path.to_string())
                .chain(others)
                .flat_map(|spelling| {
                    if normalization_blind {
                        let nfc = crate::unicode_norm::nfc(&spelling);
                        let nfd = crate::unicode_norm::nfd(&spelling);
                        vec![spelling, nfc, nfd]
                    } else {
                        vec![spelling]
                    }
                })
                .collect()
        };
        let asked = uniq_strings(paths.iter().flat_map(|path| names(path)));
        let mut args: Vec<&str> = Vec::new();
        if case_blind {
            args.extend(["-c", "core.ignorecase=true"]);
        }
        args.extend(["-c", "core.sparseCheckout=false", "check-attr"]);
        if matches!(view, View::Head(_)) {
            args.push("--cached");
        }
        args.extend(["-z", "--stdin", "filter", "working-tree-encoding", "ident"]);
        let index = match view {
            View::Head(index) | View::TreeOnly(index) => Some(index),
            View::Live => None,
        };
        let input: String = asked.iter().map(|name| format!("{name}\0")).collect();
        let out = self.run(&args, index, Some(input.as_bytes()));
        if out.code != 0 {
            return Err(fail("check-attr", "could not read the attributes in force", Some(&out)));
        }
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let fields: Vec<&str> = text.split('\0').collect();
        let mut set: HashSet<&str> = HashSet::new();
        let mut at = 0;
        while at + 2 < fields.len() {
            let (name, attribute, value) = (fields[at], fields[at + 1], fields[at + 2]);
            if !(value == "unspecified" || value == "unset" || (attribute == "ident" && value == "false")) {
                set.insert(name);
            }
            at += 3;
        }
        Ok(paths
            .iter()
            .filter(|path| spelled.get(path.as_str()).is_some_and(Option::is_none) || names(path).iter().any(|name| set.contains(name.as_str())))
            .cloned()
            .collect())
    }
}

fn git_would_write(path: &str) -> bool {
    !path.contains('\0')
        && path.split('/').all(|segment| !matches!(segment, "" | "." | ".."))
        && !path.split('/').any(|segment| {
            let folded = segment.to_lowercase();
            let folded = folded.trim_end_matches(['.', ' ']);
            folded == ".git" || folded == "git~1" || segment.eq_ignore_ascii_case("..namedfork")
        })
}

fn sha1_blob(bytes: &[u8]) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    context.update(format!("blob {}\0", bytes.len()).as_bytes());
    context.update(bytes);
    context.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn really_changed(work_tree: &Path, change: &Change) -> bool {
    use std::os::unix::fs::MetadataExt;
    if change.status != 'M' || change.old_mode != change.new_mode || !change.new_id.bytes().all(|b| b == b'0') || change.old_id.len() != 40 {
        return true;
    }
    let path = work_tree.join(&change.path);
    let Ok(before) = std::fs::symlink_metadata(&path) else { return true };
    if before.file_type().is_symlink() {
        return !(change.new_mode == SYMLINK
            && std::fs::read_link(&path).is_ok_and(|target| sha1_blob(target.as_os_str().as_encoded_bytes()) == change.old_id));
    }
    if !before.is_file() || !FILE_MODES.contains(&change.new_mode.as_str()) || before.len() > HASH_CAP {
        return true;
    }
    let Ok(bytes) = std::fs::read(&path) else { return true };
    let Ok(after) = std::fs::symlink_metadata(&path) else { return true };
    !(sha1_blob(&bytes) == change.old_id
        && bytes.len() as u64 == before.len()
        && after.len() == before.len()
        && after.mtime_nsec() == before.mtime_nsec()
        && after.mtime() == before.mtime()
        && after.ctime() == before.ctime()
        && after.ctime_nsec() == before.ctime_nsec()
        && after.nlink() == 1)
}

fn still_on_disk(work_tree: &Path, path: &str) -> bool {
    if path.contains('\u{fffd}') {
        return true;
    }
    let segments: Vec<&str> = path.split('/').collect();
    let mut at = work_tree.to_path_buf();
    for segment in &segments[..segments.len().saturating_sub(1)] {
        at.push(segment);
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(error) if gone(&error) => break,
            Err(_) => return true,
        }
    }
    match std::fs::metadata(work_tree.join(path)) {
        Ok(meta) => !meta.is_dir(),
        Err(error) => !gone(&error),
    }
}

fn gone(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(libc::ENOTDIR)
}

#[derive(PartialEq)]
enum InfoAttributes {
    None { bytes: Option<Vec<u8>>, stamp: Option<(u64, u64, i64, i64, i64, i64)> },
    Touches,
    Unreadable,
}

fn info_attributes(common_dir: &Path) -> InfoAttributes {
    use std::os::unix::fs::MetadataExt;
    let path = common_dir.join("info").join("attributes");
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => return InfoAttributes::Unreadable,
        Err(error) if gone(&error) => return InfoAttributes::None { bytes: None, stamp: None },
        Err(_) => return InfoAttributes::Unreadable,
    };
    let Ok(bytes) = std::fs::read(&path) else { return InfoAttributes::Unreadable };
    if bytes.len() as u64 != meta.len() {
        return InfoAttributes::Unreadable;
    }
    let stamp = Some((meta.ino(), meta.len(), meta.mtime(), meta.mtime_nsec(), meta.ctime(), meta.ctime_nsec()));
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let lines: Vec<&str> = body
        .split('\n')
        .map(|line| line.split('\0').next().unwrap_or(""))
        .filter(|line| !line.trim_start_matches([' ', '\t', '\r']).starts_with('#'))
        .collect();
    let rule = regex::Regex::new(r#"(?:^|\s|")[-!]?(?:filter|working-tree-encoding|ident)(?:=|\s|$)"#).expect("static regex");
    let macro_or_quoted = regex::Regex::new(r#"^[ \t\r]*(?:\[attr\]|")"#).expect("static regex");
    let touches = text.split('\n').any(|line| line.len() >= 2048) || lines.iter().any(|line| macro_or_quoted.is_match(line) || rule.is_match(line));
    if touches { InfoAttributes::Touches } else { InfoAttributes::None { bytes: Some(bytes), stamp } }
}

fn same_info(before: &InfoAttributes, after: &InfoAttributes) -> bool {
    matches!(after, InfoAttributes::None { .. }) && before == after
}

fn scratch_dir(name: &str) -> Result<Scratch, Stop> {
    let id = uuid::Uuid::new_v4().simple().to_string();
    let dir = crate::runtime_env::temp_dir().join(format!("{name}-{}-{}", std::process::id(), &id[..12]));
    std::fs::create_dir(&dir).map_err(|error| fail("scratch-index", &error.to_string(), None))?;
    Ok(Scratch(dir))
}

fn case_blind(repo: &Repo) -> bool {
    use std::os::unix::fs::MetadataExt;
    let work_tree = &repo.layout.work_tree;
    let same = match (std::fs::metadata(work_tree.join(".git")), std::fs::metadata(work_tree.join(".GIT"))) {
        (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
        _ => false,
    };
    let ignorecase = repo.run(&["config", "--bool", "core.ignorecase"], None, None);
    cfg!(target_os = "macos") || same || (ignorecase.code == 0 && ignorecase.text().trim() == "true")
}

fn max_bundle_bytes() -> u64 {
    crate::config::growthbook_feature("tengu_ccr_bundle_max_bytes").and_then(|value| value.as_u64()).unwrap_or(104_857_600)
}

struct Inspection {
    base: String,
    base_tree: String,
    index_tree: String,
    staged: Vec<Change>,
    working: Vec<Change>,
}

fn inspect(repo: &Repo) -> Result<Option<Inspection>, Stop> {
    let head = repo.run(&["rev-parse", "-q", "--verify", "HEAD"], None, None);
    if head.code != 0 {
        return if head.exit_code == Some(1) { Ok(None) } else { Err(git_fail("rev-parse", &head)) };
    }
    let head_id = head.text().trim().to_string();
    let commit = repo.run(&["rev-parse", "-q", "--verify", &format!("{head_id}^{{commit}}")], None, None);
    if commit.code != 0 {
        let kind = repo.run(&["cat-file", "-t", &head_id], None, None);
        return Err(if kind.code == 0 && matches!(kind.text().trim(), "tree" | "blob") {
            fail("verify", "HEAD names a tree or blob, not a commit", None)
        } else {
            fail("rev-parse", if commit.stderr.is_empty() { "HEAD is not a commit" } else { &commit.stderr }, Some(&commit))
        });
    }
    let base = commit.text().trim().to_string();
    let base_tree_out = repo.run(&["rev-parse", "-q", "--verify", &format!("{base}^{{tree}}")], None, None);
    if base_tree_out.code != 0 {
        return Err(fail("rev-parse", "HEAD could not be read back as the commit its id names", Some(&base_tree_out)));
    }
    let base_tree = base_tree_out.text().trim().to_string();
    let index_tree = repo.write_tree(None)?;
    let staged = repo.tree_changes(&base_tree, &index_tree)?;
    let files_out = repo.run(&["--no-optional-locks", "diff-files", "-z", "--no-renames", "--ignore-submodules=dirty"], None, None);
    let Some(dirty) = (files_out.code == 0).then(|| parse_raw(&files_out.stdout)).flatten() else {
        return Err(git_fail("diff-files", &files_out));
    };
    if dirty.iter().chain(staged.iter()).any(|change| change.path.contains('\u{fffd}')) {
        return Err(fail("path-encoding", "a changed path is not valid UTF-8", None));
    }
    let held = repo.entries(&base_tree, &dirty.iter().map(|change| change.path.clone()).collect::<Vec<_>>())?;
    let zeros = "0".repeat(base_tree.len());
    let dirty_paths: HashSet<&str> = dirty.iter().map(|change| change.path.as_str()).collect();
    let mut working: Vec<Change> = staged.iter().filter(|change| !dirty_paths.contains(change.path.as_str())).cloned().collect();
    for change in &dirty {
        let in_head = held.get(&change.path);
        if change.status == 'D' {
            if let Some((mode, id)) = in_head {
                working.push(Change {
                    path: change.path.clone(),
                    status: 'D',
                    old_mode: mode.clone(),
                    new_mode: "000000".into(),
                    old_id: id.clone(),
                    new_id: zeros.clone(),
                });
            }
            continue;
        }
        working.push(Change {
            path: change.path.clone(),
            status: if in_head.is_some() { 'M' } else { 'A' },
            old_mode: in_head.map_or_else(|| "000000".to_string(), |(mode, _)| mode.clone()),
            new_mode: change.new_mode.clone(),
            old_id: in_head.map_or_else(|| zeros.clone(), |(_, id)| id.clone()),
            new_id: zeros.clone(),
        });
    }
    Ok(Some(Inspection { base, base_tree, index_tree, staged, working }))
}

fn indexes_agree(repo: &Repo, scratch: &Path, base_tree: &str) -> Result<bool, Stop> {
    let same = |excluded: &[String]| -> Result<bool, Stop> { Ok(repo.listing(Some(scratch), excluded)? == repo.listing(None, excluded)?) };
    if same(&[])? {
        return Ok(true);
    }
    let added_or_gone = repo.run_env(&["diff-files", "-z", "--name-only", "--diff-filter=AD", "--ignore-submodules=dirty"], None, None, &literal_env());
    if added_or_gone.code != 0 {
        return Err(git_fail("read-tree", &added_or_gone));
    }
    let named: Vec<String> =
        String::from_utf8_lossy(&added_or_gone.stdout).split('\0').filter(|path| !path.is_empty()).map(str::to_string).collect();
    let held = repo.entries(base_tree, &named)?;
    let intents: Vec<String> = named.into_iter().filter(|path| !held.contains_key(path)).collect();
    if intents.is_empty() || intents.iter().any(|path| !git_would_write(path)) {
        return Ok(false);
    }
    same(&intents)
}

fn sorted(kept: &[Kept]) -> Vec<String> {
    let mut paths: Vec<String> = kept.iter().map(|kept| kept.path.clone()).collect();
    paths.sort();
    paths
}

fn ids_of(work_tree: &Path, path: &str) -> Vec<String> {
    super::stage::file_ids(work_tree, path, HASH_CAP).unwrap_or_default()
}

fn run(layout: &Layout) -> Result<Capture, Stop> {
    let repo = Repo { layout };
    let work_tree = layout.work_tree.as_path();
    let Some(inspection) = inspect(&repo)? else { return Ok(Capture::None { left_out: Vec::new() }) };
    let Inspection { base, base_tree, index_tree, staged, working } = inspection;
    let id_len = base_tree.len();
    let forged: Vec<Kept> = staged
        .iter()
        .chain(working.iter())
        .map(|change| change.path.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|path| !git_would_write(path))
        .map(|path| Kept { path, why: Why::Forged })
        .collect();
    if !forged.is_empty() {
        return Err(Stop::Refused(forged));
    }
    let credential_staged: Vec<&Change> = staged.iter().filter(|change| named_like_credentials(&change.path)).collect();
    let credential_staged_paths: HashSet<&str> = credential_staged.iter().map(|change| change.path.as_str()).collect();
    let credential_working: Vec<&Change> = working
        .iter()
        .filter(|change| named_like_credentials(&change.path) && !credential_staged_paths.contains(change.path.as_str()))
        .filter(|change| really_changed(work_tree, change))
        .collect();
    let both: Vec<&Change> = credential_staged.iter().chain(credential_working.iter()).copied().collect();
    let added: Vec<String> = uniq_strings(both.iter().filter(|change| change.status == 'A').map(|change| change.path.clone()));
    let changed_names: Vec<String> =
        uniq_strings(both.iter().filter(|change| change.status != 'D' && !added.contains(&change.path)).map(|change| change.path.clone()));
    let resurrected: Vec<String> = uniq_strings(
        both.iter()
            .map(|change| change.path.clone())
            .filter(|path| !added.contains(path) && !changed_names.contains(path) && still_on_disk(work_tree, path)),
    );
    let mut left_out: Vec<Kept> = added
        .iter()
        .map(|path| Kept { path: path.clone(), why: Why::Added })
        .chain(changed_names.iter().map(|path| Kept { path: path.clone(), why: Why::Changed }))
        .chain(resurrected.iter().map(|path| Kept { path: path.clone(), why: Why::Resurrected }))
        .collect();
    left_out.sort_by(|a, b| a.path.cmp(&b.path));
    let credential_kept: HashSet<String> = left_out.iter().map(|kept| kept.path.clone()).collect();
    let staged_paths: Vec<String> = staged.iter().map(|change| change.path.clone()).collect();
    let staged_set: HashSet<&str> = staged_paths.iter().map(String::as_str).collect();
    let staged_deleted: HashSet<&str> = staged.iter().filter(|change| change.status == 'D').map(|change| change.path.as_str()).collect();
    let changed: Vec<&Change> = working
        .iter()
        .filter(|change| credential_kept.contains(&change.path) || staged_set.contains(change.path.as_str()) || really_changed(work_tree, change))
        .collect();
    if changed.is_empty() && index_tree == base_tree {
        return Ok(Capture::None { left_out: sorted(&left_out) });
    }
    let scratch = scratch_dir("claude-seed-index")?;
    let index = scratch.0.join("index");
    let output = format!("--index-output={}", index.display());
    let read = repo.run(&["read-tree", "--no-recurse-submodules", &output, "-m", &index_tree], None, None);
    if read.code != 0 {
        return Err(git_fail("read-tree", &read));
    }
    if !indexes_agree(&repo, &index, &base_tree)? {
        return Err(fail(
            "read-tree",
            "the index changed while it was read, or its trees do not list what it holds (an object is not what its id names) \u{2014} retry",
            None,
        ));
    }
    if repo.write_tree(None)? != index_tree {
        return Err(fail("read-tree", "the index changed while the uncommitted changes were being read \u{2014} retry", None));
    }
    let mut index_side = index_tree.clone();
    if !credential_kept.is_empty() {
        repo.restore(&index, &base_tree, &credential_kept.iter().cloned().collect::<Vec<_>>())?;
        index_side = repo.write_tree(Some(&index))?;
    }
    let allowed = |path: &str| !credential_kept.contains(path) && !named_like_credentials(path);
    let deleted_credentials: Vec<String> = changed
        .iter()
        .filter(|change| change.status == 'D' && !credential_kept.contains(&change.path) && named_like_credentials(&change.path))
        .map(|change| change.path.clone())
        .collect();
    let directories: HashSet<String> = changed
        .iter()
        .filter(|change| change.status == 'D' || change.new_mode == GITLINK || !change.new_id.bytes().all(|b| b == b'0'))
        .filter(|change| std::fs::metadata(work_tree.join(&change.path)).is_ok_and(|meta| meta.is_dir()))
        .map(|change| change.path.clone())
        .collect();
    let to_lay: Vec<String> = uniq_strings(changed.iter().map(|change| change.path.clone()))
        .into_iter()
        .filter(|path| !directories.contains(path) && allowed(path))
        .collect();
    let to_lay_set: HashSet<&str> = to_lay.iter().map(String::as_str).collect();
    let staged_allowed: Vec<String> = staged_paths.iter().filter(|path| allowed(path)).cloned().collect();
    let staged_files: Vec<&Change> = staged.iter().filter(|change| change.status != 'D').collect();
    let staged_map: HashMap<String, (String, String)> =
        staged_files.iter().map(|change| (change.path.clone(), (change.new_id.clone(), change.new_mode.clone()))).collect();
    let Some(scratch_entries) = repo.stage_entries(Some(&index), None) else {
        return Err(fail("ls-files", "could not list the index", None));
    };
    let staged_by_id: HashMap<&str, &str> = staged_files.iter().map(|change| (change.new_id.as_str(), change.path.as_str())).collect();
    let elsewhere: Vec<String> = scratch_entries
        .iter()
        .filter(|(path, (_, id))| git_would_write(path) && staged_by_id.get(id.as_str()).is_some_and(|at| at != path))
        .map(|(path, _)| path.clone())
        .collect();
    let withheld_tracked: HashMap<String, String> = scratch_entries
        .iter()
        .filter(|(path, _)| git_would_write(path) && named_like_credentials(path))
        .map(|(path, (_, id))| (path.clone(), id.clone()))
        .collect();
    let case_blind = case_blind(&repo);
    let mut withheld_ids: HashSet<String> = HashSet::new();
    let mut filtered: BTreeSet<String> = BTreeSet::new();
    let candidates: Vec<String> =
        uniq_strings(changed.iter().map(|change| change.path.clone()).chain(staged_paths.iter().cloned()).chain(elsewhere.iter().cloned()));
    if !candidates.is_empty() {
        let head_view = scratch.0.join("head.index");
        let view = repo.run(&["read-tree", &base], Some(&head_view), None);
        if view.code != 0 {
            return Err(fail("check-attr", T9E, Some(&view)));
        }
        filtered = repo.governed(&candidates, View::Head(&head_view), case_blind)?;
        let held_back: Vec<String> = uniq_strings(candidates.iter().filter(|path| filtered.contains(*path)).cloned().chain(credential_kept.iter().cloned()));
        if !held_back.is_empty() || !withheld_tracked.is_empty() {
            let in_head = repo.entries(&base_tree, &held_back)?;
            let kept_back: HashSet<String> = filtered.iter().cloned().chain(credential_kept.iter().cloned()).collect();
            let mut ids: Vec<String> = in_head.values().map(|(_, id)| id.clone()).collect();
            ids.extend(staged_files.iter().filter(|change| kept_back.contains(&change.path)).map(|change| change.new_id.clone()));
            for path in uniq_strings(kept_back.iter().cloned().chain(withheld_tracked.keys().cloned())) {
                let found = ids_of(work_tree, &path);
                let indexed = withheld_tracked.get(&path).cloned().unwrap_or_default();
                if kept_back.contains(&path) || !found.contains(&indexed) {
                    ids.extend(found);
                }
            }
            withheld_ids = ids.into_iter().filter(|id| id != EMPTY_BLOB).collect();
            for change in &staged_files {
                if withheld_ids.contains(&change.new_id) && allowed(&change.path) {
                    filtered.insert(change.path.clone());
                }
            }
        }
        let filtered_staged: Vec<String> = staged_allowed.iter().filter(|path| filtered.contains(*path)).cloned().collect();
        if !filtered_staged.is_empty() {
            repo.restore(&index, &base_tree, &filtered_staged)?;
            index_side = repo.write_tree(Some(&index))?;
            left_out.extend(filtered_staged.iter().map(|path| Kept { path: path.clone(), why: Why::Filtered }));
        }
    }
    let filtered_early: HashSet<String> = left_out.iter().filter(|kept| kept.why == Why::Filtered).map(|kept| kept.path.clone()).collect();
    let staged_only: Vec<String> = staged_files
        .iter()
        .filter(|change| change.new_mode != GITLINK && allowed(&change.path) && !to_lay_set.contains(change.path.as_str()))
        .filter(|change| !std::fs::metadata(work_tree.join(&change.path)).is_ok_and(|meta| meta.is_dir()))
        .map(|change| change.path.clone())
        .collect();
    let read_paths: Vec<String> = uniq_strings(to_lay.iter().cloned().chain(staged_only.iter().cloned()));
    let mut deleted_here: Vec<String> = Vec::new();
    let mut laid: Vec<String> = Vec::new();
    let mut laid_ids: HashMap<String, (String, String)> = HashMap::new();
    let mut kept_as_staged: Vec<String> = Vec::new();
    let mut stage_dir: Option<Scratch> = None;
    if !read_paths.is_empty() {
        let dir = scratch_dir("claude-seed-stage")?;
        let staged_read = match super::stage::stage(work_tree, &dir.0, &read_paths, 2 * max_bundle_bytes()) {
            Ok(staged_read) => staged_read,
            Err(super::stage::Refused(why)) => return Err(fail("stage", &why, None)),
        };
        let read_set: HashSet<&str> = read_paths.iter().map(String::as_str).collect();
        if let Some(entry) = staged_read
            .entries
            .iter()
            .find(|entry| matches!(entry, Entry::Changed { .. }) && (!read_set.contains(entry.path()) || super::stage::is_attributes_file(entry.path())))
        {
            return Err(fail("stage", &format!("{} changed while it was being read", entry.path()), None));
        }
        let stage_layout = Layout { work_tree: dir.0.clone(), ..layout.clone() };
        let staged_repo = Repo { layout: &stage_layout };
        let to_check: Vec<String> = uniq_strings(
            staged_read
                .entries
                .iter()
                .filter(|entry| !matches!(entry, Entry::Absent { .. }) && read_set.contains(entry.path()))
                .map(|entry| entry.path().to_string())
                .chain(staged_files.iter().filter(|change| change.new_mode != GITLINK && allowed(&change.path)).map(|change| change.path.clone())),
        );
        let info_before = info_attributes(&layout.common_dir);
        match info_before {
            InfoAttributes::None { .. } => {}
            InfoAttributes::Touches => {
                return Err(fail(
                    "check-attr",
                    ".git/info/attributes sets or unsets filter attributes (or defines a macro, quotes a pattern, or holds a line of 2,048 bytes or more)",
                    None,
                ))
            }
            InfoAttributes::Unreadable => return Err(fail("check-attr", ".git/info/attributes could not be read as a plain file", None)),
        }
        let empty_index = scratch.0.join("empty.index");
        let in_stage = staged_repo.governed(&to_check, View::Live, case_blind)?;
        let on_their_own = staged_repo.governed(&to_check, View::TreeOnly(&empty_index), case_blind)?;
        let newly: BTreeSet<String> = in_stage.union(&on_their_own).filter(|path| !filtered.contains(*path)).cloned().collect();
        let mut new_ids: Vec<String> = staged_files.iter().filter(|change| newly.contains(&change.path)).map(|change| change.new_id.clone()).collect();
        for path in &newly {
            new_ids.extend(ids_of(work_tree, path));
        }
        let new_ids: HashSet<String> = new_ids.into_iter().filter(|id| id != EMPTY_BLOB).collect();
        let same_content: Vec<String> = staged_files
            .iter()
            .filter(|change| new_ids.contains(&change.new_id) && allowed(&change.path) && !newly.contains(&change.path) && !filtered.contains(&change.path))
            .map(|change| change.path.clone())
            .collect();
        withheld_ids.extend(new_ids);
        let governed_now: Vec<String> = uniq_strings(
            in_stage
                .iter()
                .chain(on_their_own.iter())
                .cloned()
                .chain(staged_read.entries.iter().map(|entry| entry.path().to_string()).filter(|path| filtered.contains(path)))
                .chain(same_content.iter().cloned()),
        );
        if !same_info(&info_before, &info_attributes(&layout.common_dir)) {
            return Err(fail("check-attr", ".git/info/attributes changed while the attributes were read", None));
        }
        let restore_now: Vec<String> =
            uniq_strings(staged_allowed.iter().filter(|path| newly.contains(*path)).cloned().chain(same_content.iter().cloned()));
        if !restore_now.is_empty() {
            repo.restore(&index, &base_tree, &restore_now)?;
            index_side = repo.write_tree(Some(&index))?;
        }
        let read_back: Vec<Kept> = staged_read
            .entries
            .iter()
            .filter(|entry| read_set.contains(entry.path()) && !filtered_early.contains(entry.path()))
            .filter_map(|entry| match entry {
                Entry::Hardlinked { path } => Some(Kept { path: path.clone(), why: Why::Hardlinked }),
                Entry::Changed { path } => Some(Kept { path: path.clone(), why: Why::Unstable }),
                _ => None,
            })
            .collect();
        let named_back: HashSet<String> = filtered_early.iter().cloned().chain(read_back.iter().map(|kept| kept.path.clone())).collect();
        let also_filtered: Vec<Kept> =
            governed_now.iter().filter(|path| !named_back.contains(*path)).map(|path| Kept { path: path.clone(), why: Why::Filtered }).collect();
        let held_here: HashSet<String> =
            read_back.iter().chain(also_filtered.iter()).map(|kept| kept.path.clone()).chain(governed_now.iter().cloned()).collect();
        left_out.extend(read_back);
        left_out.extend(also_filtered);
        // Unseen entries must read the same in both copies of the index.
        let readable: Vec<String> = staged_read
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::File { .. } | Entry::Symlink { .. }))
            .map(|entry| entry.path().to_string())
            .collect();
        let Some(live_tags) = repo.tags(None, &readable) else { return Err(fail("ls-files", "could not list the index entries", None)) };
        let compared: Vec<String> = readable.iter().filter(|path| !held_here.contains(*path)).cloned().collect();
        let Some(scratch_tags) = repo.tags(Some(&index), &compared) else { return Err(fail("ls-files", "could not list the index entries", None)) };
        if compared.iter().any(|path| live_tags.unseen.contains(path) != scratch_tags.unseen.contains(path)) {
            return Err(rewritten("an entry this upload read was marked assume-unchanged or skip-worktree in one copy of the index and not the other since the build began"));
        }
        let dirty_here: HashSet<&str> = changed.iter().filter(|change| change.new_id.bytes().all(|b| b == b'0')).map(|change| change.path.as_str()).collect();
        kept_as_staged = readable
            .iter()
            .filter(|path| live_tags.unseen.contains(*path) && staged_map.contains_key(*path) && !dirty_here.contains(path.as_str()) && !held_here.contains(*path))
            .cloned()
            .collect();
        let not_laid: HashSet<String> = held_here.iter().cloned().chain(kept_as_staged.iter().cloned()).collect();
        let mut link_entries = String::new();
        for entry in &staged_read.entries {
            let Entry::Symlink { path, target } = entry else { continue };
            if not_laid.contains(path) {
                continue;
            }
            if std::str::from_utf8(target).is_err() {
                return Err(fail("path-encoding", &format!("{path}: link target is not valid UTF-8"), None));
            }
            let out = repo.run(&["hash-object", "-w", "--stdin"], None, Some(target.as_slice()));
            if out.code != 0 {
                return Err(git_fail("hash-object", &out));
            }
            let id = out.text().trim().to_lowercase();
            link_entries.push_str(&format!("{SYMLINK} {id}\t{path}\0"));
            laid_ids.insert(path.clone(), (SYMLINK.to_string(), id));
            laid.push(path.clone());
        }
        if !link_entries.is_empty() {
            let out = repo.run(&["update-index", "-z", "--index-info"], Some(&index), Some(link_entries.as_bytes()));
            if out.code != 0 {
                return Err(git_fail("update-index", &out));
            }
        }
        // Tracked files missing on disk are recorded deleted.
        let absent: Vec<String> = staged_read
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Absent { .. }) && to_lay_set.contains(entry.path()))
            .map(|entry| entry.path().to_string())
            .collect();
        let Some(absent_tags) = repo.tags(Some(&index), &absent) else { return Err(fail("ls-files", "could not list the index entries", None)) };
        let missing: Vec<String> = absent.iter().filter(|path| !absent_tags.skip_worktree.contains(*path)).cloned().collect();
        deleted_here = missing.iter().filter(|path| !staged_deleted.contains(path.as_str())).cloned().collect();
        repo.remove(&index, id_len, &missing)?;
        // The copies are laid with git's own conversions, from the stage.
        let files: Vec<String> = staged_read
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::File { .. }) && !not_laid.contains(entry.path()))
            .map(|entry| entry.path().to_string())
            .collect();
        if !files.is_empty() {
            let replay = scratch.0.join("replay.index");
            std::fs::copy(&index, &replay).map_err(|error| fail("scratch-index", &error.to_string(), None))?;
            let Some(before_lay) = staged_repo.tags(Some(&replay), &files) else {
                return Err(fail("update-index", "the laid paths could not be listed", None));
            };
            if !before_lay.unseen.is_empty() {
                return Err(rewritten("an entry this upload is about to lay was marked assume-unchanged or skip-worktree in the scratch index since it was written"));
            }
            let names: String = files.iter().map(|path| format!("{path}\0")).collect();
            let lay = |into: &Path| -> GitOut {
                let run = |extra: &[&str]| {
                    let mut args = vec!["-c", "core.bigFileThreshold=512m", "-c", "core.checkStat=default", "-c", "core.trustctime=true", "update-index"];
                    args.extend_from_slice(extra);
                    args.extend(["-z", "--add", "--stdin"]);
                    staged_repo.run(&args, Some(into), Some(names.as_bytes()))
                };
                let first = run(&["--ignore-skip-worktree-entries"]);
                if first.exit_code == Some(UNKNOWN_OPTION) { run(&[]) } else { first }
            };
            let out = lay(&index);
            if out.code != 0 {
                return Err(git_fail("update-index", &out));
            }
            let replayed = lay(&replay);
            let learned = (replayed.code == 0).then(|| staged_repo.stage_entries(Some(&replay), Some(&files))).flatten();
            let Some(learned) = learned.filter(|learned| files.iter().all(|path| learned.contains_key(path))) else {
                return Err(fail("update-index", "the lay could not be replayed to learn the laid entries", None));
            };
            let copies: HashMap<&str, &super::stage::StagedCopy> = staged_read
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    Entry::File { path, copy } => Some((path.as_str(), copy)),
                    _ => None,
                })
                .collect();
            let old_modes: HashMap<&str, &str> = changed
                .iter()
                .map(|change| (change.path.as_str(), change.old_mode.as_str()))
                .chain(staged.iter().map(|change| (change.path.as_str(), change.new_mode.as_str())))
                .collect();
            if files.iter().any(|path| {
                let mode = learned.get(path).map(|(mode, _)| mode.as_str());
                !(mode.is_some_and(|mode| FILE_MODES.contains(&mode)) || (mode == Some(SYMLINK) && old_modes.get(path.as_str()) == Some(&SYMLINK)))
            }) {
                return Err(rewritten("an entry this upload laid as a file is recorded as something else in the scratch index"));
            }
            if files.iter().any(|path| {
                let id = learned.get(path).map(|(_, id)| id.as_str());
                copies.get(path.as_str()).is_none_or(|copy| id != Some(copy.blob_id.as_str()) && id != copy.lf_blob_id.as_deref())
            }) {
                return Err(rewritten("an entry this upload laid does not hold the bytes staged for it"));
            }
            for copy_of in [index.as_path(), replay.as_path()] {
                let Some(after) = staged_repo.tags(Some(copy_of), &files) else {
                    return Err(fail("update-index", "the laid paths could not be listed", None));
                };
                if !after.unseen.is_empty() || !after.absent.is_empty() {
                    return Err(rewritten("an entry this upload laid is marked assume-unchanged or skip-worktree in the scratch index, or is no longer there by its name"));
                }
            }
            if !super::stage::copies_unchanged(&dir.0, &staged_read.copies) {
                return Err(fail("stage", "the staged copies changed while git read them", None));
            }
            if !same_info(&info_before, &info_attributes(&layout.common_dir)) {
                return Err(fail("check-attr", ".git/info/attributes changed while the changes were hashed", None));
            }
            for path in &files {
                if let Some((mode, id)) = learned.get(path) {
                    laid_ids.insert(path.clone(), (mode.clone(), id.clone()));
                    laid.push(path.clone());
                }
            }
        }
        stage_dir = Some(dir);
    }
    repo.remove(&index, id_len, &deleted_credentials)?;
    let mut work_side = repo.write_tree(Some(&index))?;
    drop(stage_dir);
    let scan = |tree: &str| -> Result<Vec<Kept>, Stop> {
        let mut found: Vec<Kept> = repo
            .tree_changes(&base_tree, tree)?
            .into_iter()
            .filter(|change| change.status != 'D' && (!git_would_write(&change.path) || named_like_credentials(&change.path)))
            .map(|change| Kept {
                why: if !git_would_write(&change.path) {
                    Why::Forged
                } else if change.status == 'A' {
                    Why::Added
                } else {
                    Why::Changed
                },
                path: change.path,
            })
            .collect();
        found.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(found)
    };
    let late: Vec<Kept> = scan(&work_side)?.into_iter().filter(|kept| kept.why != Why::Forged).collect();
    if !late.is_empty() {
        repo.restore(&index, &base_tree, &late.iter().map(|kept| kept.path.clone()).collect::<Vec<_>>())?;
        work_side = repo.write_tree(Some(&index))?;
        left_out.extend(late);
    }
    let mut remaining: Vec<Kept> = Vec::new();
    for tree in uniq_strings([work_side.clone(), index_side.clone()]) {
        for kept in scan(&tree)? {
            if !remaining.iter().any(|known| known.path == kept.path) {
                remaining.push(kept);
            }
        }
    }
    if !remaining.is_empty() {
        return Err(Stop::Refused(remaining));
    }
    let index_changes = repo.tree_changes(&base_tree, &index_side)?;
    let same: Vec<Kept> = index_changes
        .iter()
        .filter(|change| change.status != 'D' && withheld_ids.contains(&change.new_id))
        .map(|change| Kept { path: change.path.clone(), why: Why::SameBytes })
        .collect();
    if !same.is_empty() {
        return Err(Stop::Refused(same));
    }
    let work_changes = if work_side == index_side { index_changes.clone() } else { repo.tree_changes(&base_tree, &work_side)? };
    if work_side != index_side {
        let laid_set: HashSet<&str> = laid.iter().map(String::as_str).collect();
        let same: Vec<Kept> = work_changes
            .iter()
            .filter(|change| change.status != 'D' && !laid_set.contains(change.path.as_str()) && withheld_ids.contains(&change.new_id))
            .map(|change| Kept { path: change.path.clone(), why: Why::SameBytes })
            .collect();
        if !same.is_empty() {
            return Err(Stop::Refused(same));
        }
    }
    // Entries kept as the index had them are what both trees hold.
    if !kept_as_staged.is_empty() {
        let wrong = kept_as_staged.iter().any(|path| {
            [&index_changes, &work_changes].iter().any(|changes| {
                let found = changes.iter().find(|change| &change.path == path);
                match (found, staged_map.get(path)) {
                    (Some(change), Some((id, mode))) => change.status == 'D' || &change.new_id != id || &change.new_mode != mode,
                    _ => true,
                }
            })
        });
        if wrong {
            return Err(rewritten("a staged entry this upload left as the index had it was replaced in the scratch index before the trees were written"));
        }
    }
    // The entries laid are what the work-tree side holds.
    if !laid.is_empty() {
        let in_tree: HashMap<&str, &Change> = work_changes.iter().map(|change| (change.path.as_str(), change)).collect();
        let unchanged: Vec<String> = laid.iter().filter(|path| !in_tree.contains_key(path.as_str())).cloned().collect();
        let held = repo.entries(&base_tree, &unchanged)?;
        let wrong = laid.iter().any(|path| {
            let found: Option<(String, String)> = match in_tree.get(path.as_str()) {
                Some(change) if change.status == 'D' => None,
                Some(change) => Some((change.new_mode.clone(), change.new_id.clone())),
                None => held.get(path).cloned(),
            };
            let wanted = laid_ids.get(path).map(|(mode, id)| (format!("{mode:0>6}"), id.clone()));
            found.is_none() || found != wanted
        });
        if wrong {
            return Err(rewritten("an entry this upload laid was replaced in the scratch index before the work tree was written"));
        }
    }
    if work_side == base_tree && index_side == base_tree {
        return Ok(Capture::None { left_out: sorted(&left_out) });
    }
    let branch_out = repo.run(&["symbolic-ref", "-q", "HEAD"], None, None);
    let branch = if branch_out.code == 0 {
        branch_out.text().trim().trim_start_matches("refs/heads/").to_string()
    } else {
        "(no branch)".to_string()
    };
    let subject_out = repo.run(&["rev-list", "--max-count=1", "--format=%h %s", &base, "--"], None, None);
    let subject = if subject_out.code == 0 { subject_out.text().trim().lines().last().unwrap_or("").to_string() } else { String::new() };
    let label = format!("{branch}: {subject}");
    let identity: Vec<(&str, String)> = STASH_IDENTITY.iter().map(|(name, value)| (*name, value.to_string())).collect();
    let index_commit = repo.run_env(&["commit-tree", &index_side, "-p", &base, "-m", &format!("index on {label}")], None, None, &identity);
    if index_commit.code != 0 {
        return Err(git_fail("commit-tree", &index_commit));
    }
    let index_commit = index_commit.text().trim().to_string();
    let wip = repo.run_env(&["commit-tree", &work_side, "-p", &base, "-p", &index_commit, "-m", &format!("WIP on {label}")], None, None, &identity);
    if wip.code != 0 {
        return Err(git_fail("commit-tree", &wip));
    }
    let wip = wip.text().trim().to_string();
    for (id, tree, parents) in [(&index_commit, &index_side, vec![base.clone()]), (&wip, &work_side, vec![base.clone(), index_commit.clone()])] {
        let body = repo.run(&["cat-file", "commit", id], None, None);
        let text = body.text();
        let header: Vec<&str> = text.split("\n\n").next().unwrap_or("").lines().collect();
        let tree_ok = header.first().and_then(|line| line.strip_prefix("tree ")) == Some(tree.as_str());
        let found_parents: Vec<&str> = header.iter().skip(1).map_while(|line| line.strip_prefix("parent ")).collect();
        if body.code != 0 || !tree_ok || found_parents != parents.iter().map(String::as_str).collect::<Vec<_>>() {
            return Err(fail("verify", "a commit just made could not be read back as what its id names", None));
        }
    }
    deleted_here.sort();
    Ok(Capture::Created { commit: wip, left_out: sorted(&left_out), deleted_here })
}

pub(crate) fn capture(layout: &Layout, partial_clone: bool) -> Capture {
    match run(layout) {
        Ok(capture) => capture,
        Err(Stop::Refused(kept)) => Capture::Stopped { message: refusal(&kept), reason: "uncommitted_credentials" },
        Err(Stop::Failed(failure)) => {
            let (message, reason) = failure_message(&failure, partial_clone);
            Capture::Stopped { message, reason }
        }
    }
}

use crate::util::plural;

fn cut(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}\u{2026} [+{} chars]", count - max)
}

fn printable(text: &str) -> String {
    let mut out = String::new();
    let mut in_run = false;
    for c in text.chars() {
        let hidden = c.is_control() || matches!(c, '\u{2028}' | '\u{2029}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2064}' | '\u{feff}' | '\u{ad}');
        if hidden {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

fn listed(paths: &[String], max: usize) -> String {
    let shown: Vec<String> = paths.iter().take(max).map(|path| cut(&printable(path), NAME_SHOWN)).collect();
    let more = paths.len().saturating_sub(max);
    if more > 0 { format!("{} and {more} more", shown.join(", ")) } else { shown.join(", ") }
}

pub(crate) fn left_out_notice(paths: &[String]) -> String {
    let n = paths.len();
    format!(
        "Left on this machine: {n} uncommitted {} named like credentials or keys, hard-linked to another file, kept by a git filter such as LFS, or still being written by another program while {} read ({}), {} not uploaded \u{2014} the cloud session starts with the version git already holds for {} (committed or staged), or without {}.",
        plural(n, "file", "files"),
        plural(n, "it was", "they were"),
        listed(paths, LISTED),
        plural(n, "was", "were"),
        plural(n, "it", "them"),
        plural(n, "it", "them"),
    )
}

pub(crate) fn deleted_notice(paths: &[String]) -> String {
    let n = paths.len();
    format!(
        "{n} tracked {} {} missing when read and {} uploaded as deleted ({}) \u{2014} if a build was rewriting {} just then, start the session again once it settles.",
        plural(n, "file", "files"),
        plural(n, "was", "were"),
        plural(n, "is", "are"),
        listed(paths, 3),
        plural(n, "it", "them"),
    )
}

fn refusal(kept: &[Kept]) -> String {
    let of = |why: Why| kept.iter().filter(|k| k.why == why).map(|k| k.path.clone()).collect::<Vec<_>>();
    let forged = of(Why::Forged);
    if !forged.is_empty() {
        return format!("Not uploading this working tree: git reports changed paths spelled in a way git itself never writes ({}), so this checkout's index or HEAD was edited by something other than git. Inspect it (git status, git log) before retrying.", listed(&forged, LISTED));
    }
    let same = of(Why::SameBytes);
    if !same.is_empty() {
        return format!("Not uploading this working tree: while it was read, an index entry appeared ({}) holding, byte for byte, the content of a file that stays on this machine (named like credentials or keys, or kept by a git filter) \u{2014} at a name no step of this upload put it under, so something else wrote into the index copy this upload works in while it ran. Retry; if it recurs, check what else is running in this checkout.", listed(&same, LISTED));
    }
    let hardlinked = of(Why::Hardlinked);
    if !hardlinked.is_empty() {
        let n = hardlinked.len();
        return format!("Not uploading this working tree: {n} changed {} a second hard link ({}) \u{2014} another name for what may be a file outside this tree, linked in without reading it \u{2014} so {} never read for an upload. Remove the extra link (or commit the file if it is yours), then retry.", plural(n, "file has", "files have"), listed(&hardlinked, LISTED), plural(n, "it is", "they are"));
    }
    let (added, changed, resurrected) = (of(Why::Added), of(Why::Changed), of(Why::Resurrected));
    let all: Vec<String> = kept.iter().map(|k| k.path.clone()).collect();
    let n = all.len();
    let mut parts = vec![format!("Not uploading this working tree: its uncommitted changes include {n} {} named like credentials or keys ({}).", plural(n, "file", "files"), listed(&all, LISTED))];
    if !added.is_empty() {
        let n = added.len();
        parts.push(format!("{} {} added to git's index but never committed: unless you meant to start tracking {}, take {} back out with `git rm --cached -- <file>` (the file itself stays on disk) \u{2014} if you did not add {} yourself, something else did.", listed(&added, LISTED), plural(n, "was", "were"), plural(n, "it", "them"), plural(n, "it", "them"), plural(n, "it", "them")));
    }
    if !changed.is_empty() {
        let n = changed.len();
        parts.push(format!("{} {} from what is committed: commit the change if it belongs in git; if `git status` shows no change there, running it once settled the difference \u{2014} retry; if git should not be tracking {} at all, this checkout's history was rewritten \u{2014} see `git log -- <file>`.", listed(&changed, LISTED), plural(n, "differs", "differ"), plural(n, "that file", "those files")));
    }
    if !resurrected.is_empty() {
        let n = resurrected.len();
        parts.push(format!("{} {} committed but removed from the index while the file is, or may still be, on disk: commit the removal, or if you never committed {}, see `git log -- <file>` for who did.", listed(&resurrected, LISTED), plural(n, "is", "are"), plural(n, "it", "them")));
    }
    parts.push("Then retry.".into());
    parts.join(" ")
}

const DO_NOT_RUN_GIT: &str = "Do not run git in this folder: git may act on what was put there. Use a fresh clone from the remote (with no remote: a new folder and git init), copy your files over by hand, but not the .git folder, then retry there. Keep this folder: commits that you have not pushed, other branches and stashes exist only here.";
const COMMIT_CHANGED: &str = "Commit the files that you changed by name (git add <file>, then git commit), then retry.";
const PARTIAL_CLONE: &str = "This partial clone does not hold every file of its working tree locally (a sparse checkout, or blobs never downloaded), so it cannot be uploaded without fetching from its remote, which the upload does not do \u{2014} a full clone, made without --filter, would upload. If no file is missing from the working tree, the index names an object that this repository has lost: `git fsck --name-objects` prints it as \u{201C}missing blob <id> (:<path>)\u{201D}, and `git rm --cached <path>` then `git add <path>` stores it again";

fn tree_place(dir: &str) -> String {
    if dir.is_empty() {
        "the top of the checkout".into()
    } else {
        let shown: String = dir.chars().map(|c| if c.is_control() || c == '\'' { '?' } else { c }).collect();
        format!("directory '{}'", cut(&shown, 120))
    }
}

fn failure_message(failure: &Fail, partial_clone: bool) -> (String, &'static str) {
    let step = failure.step;
    match step {
        "path-encoding" => (
            "A changed file in this checkout has a name \u{2014} or a changed symbolic link a target \u{2014} that is not valid UTF-8, which this upload cannot carry yet. Commit or rename it, then retry.".into(),
            "stash_failed",
        ),
        "verify" => ("Not uploading this working tree: its git directory holds an object that is not what its id names \u{2014} something other than git wrote it there (`git fsck` usually names it). Nothing was uploaded; repair or re-clone the repository, then retry.".into(), "git_dir_tampered"),
        "rewritten" => ("Not uploading this working tree: the scratch copy of the index this upload works in was changed by another process while the upload ran. Nothing was uploaded; retry, and if it recurs check what else is running in this checkout.".into(), "git_dir_tampered"),
        "refused-name" => (format!("Not uploading this working tree: its git index names a path git itself refuses to write (a \".git\"-like or \"git~1\" name) \u{2014} something other than git put it there. {DO_NOT_RUN_GIT}"), "git_dir_tampered"),
        "malformed-tree" => {
            let reason = format!(
                "the committed tree for {} is stored in a form git reads but does not itself write (some old tools wrote trees this way: entries out of order, or an unknown file mode). Commit a change to any file {} so git rewrites the tree, then retry.",
                tree_place(&failure.detail),
                if failure.detail.is_empty() { "at the top of the checkout" } else { "in that directory" }
            );
            (format!("Not uploading this working tree: {reason}"), "stash_failed")
        }
        "rev-parse" | "cat-file" | "diff-files" => ("Could not read the uncommitted changes of this checkout with git before uploading them (HEAD or the index is not in a state git reports on cleanly), so nothing was uploaded. Check `git status` here, then retry.".into(), "git_error"),
        "write-tree" | "read-tree" if partial_clone && failure.said == Some("object_missing") => (PARTIAL_CLONE.into(), "git_error"),
        _ => {
            let said = match failure.said {
                Some("unmerged") => Some("This checkout has an unfinished merge or rebase (git status lists the conflicted files): resolve or abort it here first, or start the session from a branch with --ref."),
                Some("index_locked") => Some("Another git process is running in this checkout; retry in a moment."),
                Some("object_missing") => Some("Retry; if it stops here again, run `git fsck` in this checkout."),
                _ => None,
            };
            let advice = match step {
                "scratch-index" => "A scratch copy of the index could not be written (next to .git/index, under ~/.claude/seed-admin, or under the temporary directory); check the disk and permissions there, then retry.",
                "stage" => "A changed file could not be copied for upload as it stands (too large in total, still being written, or not a plain file); commit or stash such files, then retry. If nothing here is really uncommitted (a copied or restored checkout), run git status once so git refreshes its index, then retry.",
                "check-attr" if failure.detail == T9E => "HEAD's .gitattributes rules could not be read reliably: retry first. If it stops here again, save each committed .gitattributes above a changed file as plain UTF-8 text with no byte-order mark (one saved as UTF-16 stops it, for example, and so does one that git lists as a submodule) and commit that; or commit all your changes; or check the repository's objects (git fsck).",
                "check-attr" => "The attributes in force could not be vouched for: in .git/info/attributes, move any filter rules, attribute macros or quoted patterns into a .gitattributes file and shorten any line of 2,048 bytes or more (or remove .git/info/attributes), or commit your changes first, then retry.",
                _ => said.unwrap_or(COMMIT_CHANGED),
            };
            (format!("Could not capture uncommitted changes (git {step}: {}). {advice}", cut(&printable(&failure.detail), DETAIL_SHOWN)), "stash_failed")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_read_as_the_reference_words_them() {
        let one = vec![".env".to_string()];
        assert!(left_out_notice(&one).starts_with("Left on this machine: 1 uncommitted file named like credentials or keys, hard-linked to another file, kept by a git filter such as LFS, or still being written by another program while it was read (.env), was not uploaded"));
        let two = vec!["a".to_string(), "b".to_string()];
        assert!(deleted_notice(&two).starts_with("2 tracked files were missing when read and are uploaded as deleted (a, b)"));
    }

    #[test]
    fn names_git_never_writes() {
        assert!(git_would_write("src/main.rs"));
        assert!(!git_would_write("a/.GIT/config"));
        assert!(!git_would_write("a//b"));
        assert!(!git_would_write("GIT~1/x"));
    }

    #[test]
    fn pathspec_batches_stay_small() {
        let many: Vec<String> = (0..5000).map(|n| format!("dir/file-{n}.txt")).collect();
        assert!(batches(&many).iter().all(|batch| batch.iter().map(|p| p.len() + 1).sum::<usize>() <= BATCH_BYTES));
    }
}
