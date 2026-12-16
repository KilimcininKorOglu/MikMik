use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::case::{self, Case, CaseSource, EntryKind, LoadError};
use super::results::PluginProblem;
use super::target::{self, segments_equal, segments_of, segments_prefix, segments_suffix, DEFAULT_EVAL_DIR, SKIPPED_DIRS};
use super::trust::{self, Mode, TrustCtx};
use super::{is_within, one_line, quote_name, strictly_inside, Refusal};

const MAX_DEPTH: usize = 16;
const WALK_BUDGET: usize = 100_000;
pub(crate) const CASE_FILES: [&str; 2] = ["case.yaml", "prompt.md"];
const UNINSPECTABLE: &str = "a component that could not be inspected";
const LEAVES_TREE: &str = "a link that leaves the tree";

fn display(path: &Path) -> String {
    trust::display_path(&path.to_string_lossy())
}

fn base_name(path: &Path) -> String {
    path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Filters {
    pub(crate) case_glob: Option<String>,
    pub(crate) tags: Option<Vec<String>>,
}

#[derive(Clone, Debug)]
pub(crate) struct DiscoverOptions {
    pub(crate) eval_dir_segments: Vec<String>,
    pub(crate) frame_root: Option<PathBuf>,
    pub(crate) adoption_decided: bool,
    pub(crate) consent_decided: bool,
    pub(crate) target_screened: bool,
}

impl Default for DiscoverOptions {
    fn default() -> Self {
        DiscoverOptions {
            eval_dir_segments: vec![DEFAULT_EVAL_DIR.into()],
            frame_root: None,
            adoption_decided: false,
            consent_decided: false,
            target_screened: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Discovered {
    pub(crate) cases: Vec<Case>,
    pub(crate) errors: Vec<LoadError>,
    pub(crate) root: PathBuf,
    pub(crate) suite: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct EnclosingVerdict {
    pub(crate) adopted: Option<PathBuf>,
    pub(crate) refused: Option<PathBuf>,
    pub(crate) named_only: Option<PathBuf>,
}

pub(crate) fn is_case_file(path: &Path) -> bool {
    CASE_FILES.contains(&base_name(path).as_str())
}

pub(crate) fn resolve_case_path(path: &Path) -> std::io::Result<PathBuf> {
    if !is_case_file(path) {
        return crate::platform::canonicalize(path);
    }
    std::fs::symlink_metadata(path)?;
    let parent = path.parent().unwrap_or(Path::new("/"));
    Ok(crate::platform::canonicalize(parent)?.join(base_name(path)))
}

pub(crate) fn real_cwd(ctx: &mut TrustCtx) -> PathBuf {
    if let Some(real) = &ctx.real_cwd {
        return real.clone();
    }
    let cwd = super::cwd();
    let real = crate::platform::canonicalize(&cwd).unwrap_or(cwd);
    ctx.real_cwd = Some(real.clone());
    real
}

pub(crate) fn within_real_cwd(dir: &Path, ctx: &mut TrustCtx) -> PathBuf {
    let real = real_cwd(ctx);
    if is_within(dir, &real) {
        real
    } else {
        dir.to_path_buf()
    }
}

fn absent(error: &std::io::Error) -> bool {
    matches!(super::errno_code(error).as_deref(), Some("ENOENT" | "ENOTDIR"))
}

fn present(path: &Path) -> bool {
    match std::fs::symlink_metadata(path) {
        Ok(_) => true,
        Err(error) => !absent(&error),
    }
}

fn has_manifest_dir(dir: &Path) -> bool {
    match std::fs::symlink_metadata(dir.join(".claude-plugin")) {
        Ok(meta) if meta.file_type().is_symlink() => return true,
        Ok(meta) if !meta.is_dir() => return false,
        Ok(_) => {}
        Err(error) => return !absent(&error),
    }
    present(&dir.join(".claude-plugin").join("plugin.json"))
}

struct Nearest {
    nearest: Option<PathBuf>,
    by_manifest: Option<PathBuf>,
}

fn nearest_marked(start: &Path, stop: Option<&Path>, ctx: &mut TrustCtx, max_depth: usize) -> Nearest {
    let skill_folder = |dir: &Path, ctx: &mut TrustCtx| -> bool {
        if let Some(known) = ctx.skill_folder_probes.get(dir) {
            return *known;
        }
        let found = target::has_skill_md(dir) && !CASE_FILES.iter().any(|name| present(&dir.join(name)));
        ctx.skill_folder_probes.insert(dir.to_path_buf(), found);
        found
    };
    let mut skill: Option<PathBuf> = None;
    let mut at = start.to_path_buf();
    let finish = |skill: Option<PathBuf>, manifest: Option<PathBuf>| match manifest {
        Some(found) => Nearest { nearest: skill.or(Some(found.clone())), by_manifest: Some(found) },
        None => Nearest { nearest: skill.clone(), by_manifest: skill },
    };
    let mut steps = 0usize;
    while steps < max_depth {
        steps += 1;
        if super::is_automount_map_dir(&at.to_string_lossy()) {
            return finish(skill, None);
        }
        if present(&at.join("plugin.json")) || has_manifest_dir(&at) {
            return finish(skill, Some(at));
        }
        if skill.is_none() && skill_folder(&at, ctx) {
            skill = Some(at.clone());
        }
        if Some(at.as_path()) == stop {
            return finish(skill, None);
        }
        let Some(parent) = at.parent().map(Path::to_path_buf) else { return finish(skill, None) };
        if parent == at {
            return finish(skill, None);
        }
        at = parent;
    }
    finish(skill, None)
}

pub(crate) fn nearest_plugin(start: &Path, stop: Option<&Path>, ctx: &mut TrustCtx, max_depth: usize) -> Option<PathBuf> {
    nearest_marked(start, stop, ctx, max_depth).nearest
}

pub(crate) fn enclosing_verdict(dir: &Path, ctx: &mut TrustCtx, mode: Mode) -> EnclosingVerdict {
    let stop = within_real_cwd(dir, ctx);
    if let Some(found) = nearest_plugin(dir, Some(&stop), ctx, usize::MAX) {
        return if trust::owned_by_user(&found, ctx, mode) {
            EnclosingVerdict { adopted: Some(found), ..Default::default() }
        } else {
            EnclosingVerdict { refused: Some(found), ..Default::default() }
        };
    }
    enclosing_beyond(dir, ctx, mode, Some(&stop))
}

pub(crate) fn enclosing_beyond(dir: &Path, ctx: &mut TrustCtx, mode: Mode, stop: Option<&Path>) -> EnclosingVerdict {
    let scope = match stop {
        Some(stop) => stop.to_path_buf(),
        None => within_real_cwd(dir, ctx),
    };
    let found = match scope.parent() {
        Some(parent) if parent != scope => nearest_plugin(parent, None, ctx, 32),
        _ => None,
    };
    let Some(found) = found else { return EnclosingVerdict::default() };
    if !trust::modes_bind(dir, ctx) || !trust::modes_bind(&found, ctx) {
        return EnclosingVerdict { named_only: Some(found), ..Default::default() };
    }
    if trust::owned_by_user(&found, ctx, mode) {
        EnclosingVerdict { adopted: Some(found), ..Default::default() }
    } else {
        EnclosingVerdict { refused: Some(found), ..Default::default() }
    }
}

enum Ancestry {
    Ok(Vec<PathBuf>),
    Climb(PathBuf),
    Unexaminable { segment: PathBuf, code: String },
}

fn ancestry(dir: &Path) -> Ancestry {
    let mut chain: Vec<PathBuf> = dir.ancestors().map(Path::to_path_buf).collect();
    chain.reverse();
    let mut reals: Vec<PathBuf> = Vec::new();
    for segment in chain {
        let link = match std::fs::symlink_metadata(&segment) {
            Ok(meta) => meta.file_type().is_symlink(),
            Err(error) => {
                return Ancestry::Unexaminable {
                    code: super::errno_code(&error).unwrap_or_else(|| "unknown error".into()),
                    segment,
                }
            }
        };
        let real = match crate::platform::canonicalize(&segment) {
            Ok(real) => real,
            Err(error) => {
                return Ancestry::Unexaminable {
                    code: super::errno_code(&error).unwrap_or_else(|| "unknown error".into()),
                    segment,
                }
            }
        };
        if link && reals.iter().any(|seen| real == *seen || strictly_inside(seen, &real)) {
            return Ancestry::Climb(segment);
        }
        reals.push(real);
    }
    reals.pop();
    Ancestry::Ok(reals)
}

fn real_eval_dir(root: &Path, segments: &[String]) -> Option<PathBuf> {
    super::vet_repo_path(root, &segments.join("/"), "eval directory", &[]).ok()?;
    crate::platform::canonicalize(segments.iter().fold(root.to_path_buf(), |acc, part| acc.join(part))).ok()
}

fn segments_below(root: &Path, target: &Path) -> Option<Vec<String>> {
    let mut chain: Vec<&Path> = target.ancestors().collect();
    chain.reverse();
    for ancestor in chain {
        let Ok(real) = crate::platform::canonicalize(ancestor) else { continue };
        if is_within(&real, root) {
            let mut out = segments_of(&target::relative(root, &real));
            out.extend(segments_of(&target::relative(ancestor, target)));
            return Some(out);
        }
    }
    None
}

fn respell(root: &Path, segments: &[String], eval_dir: &[String]) -> Vec<String> {
    use crate::platform::MetadataExt;
    let mut out = segments.to_vec();
    for index in 0..out.len().min(eval_dir.len()) {
        let (have, want) = (out[index].clone(), eval_dir[index].clone());
        if have == want {
            continue;
        }
        if have.to_lowercase() != want.to_lowercase() {
            break;
        }
        let parent = out[..index].iter().fold(root.to_path_buf(), |acc, part| acc.join(part));
        if super::vet_repo_path(&parent, &want, "eval directory", &[]).is_err() {
            break;
        }
        let (a, b) = (crate::platform::stat(parent.join(&have)), crate::platform::stat(parent.join(&want)));
        match (a, b) {
            (Ok(a), Ok(b)) if a.ino() != 0 && a.dev() == b.dev() && a.ino() == b.ino() => out[index] = want,
            _ => break,
        }
    }
    out
}

struct Route {
    opens_eval_dir: Box<dyn Fn(&Path) -> bool>,
    may_lead_to_eval_dir: Box<dyn Fn(&Path) -> bool>,
    route_independent: bool,
}

struct Walk {
    route: Route,
    skipped: Vec<LoadError>,
    root_real: PathBuf,
    typed_ancestor_reals: Vec<PathBuf>,
    reported: HashSet<PathBuf>,
    found_real: HashSet<PathBuf>,
    on_route: HashSet<String>,
    listed_at: HashMap<String, usize>,
    deferred_cuts: Vec<(String, LoadError)>,
    budget: usize,
    budget_reported: bool,
    case_dirs: BTreeSet<PathBuf>,
}

impl Walk {
    fn skip(&mut self, key: PathBuf, file: &Path, error: String) {
        if self.reported.insert(key) {
            self.skipped.push(LoadError { file: file.to_path_buf(), error });
        }
    }
}

fn debug(message: String) {
    crate::skills::debug_log_line(&message);
}

fn case_dirs(
    dir: &Path,
    eval_dir: &[String],
    frame_root: Option<&Path>,
    typed: &Path,
    ancestor_reals: Vec<PathBuf>,
) -> (Vec<PathBuf>, Vec<LoadError>) {
    if is_case_file(dir) {
        return (vec![dir.parent().unwrap_or(dir).to_path_buf()], Vec::new());
    }
    let default_dir = eval_dir.len() == 1 && eval_dir[0] == DEFAULT_EVAL_DIR;
    let below_frame = match frame_root {
        Some(frame) if !default_dir => segments_below(frame, typed),
        _ => None,
    };
    let wanted = eval_dir.to_vec();
    let (inside, route): (bool, Route) = if default_dir {
        let inside = segments_of(dir).contains(&wanted[0]) || segments_of(typed).contains(&wanted[0]);
        let w = wanted.clone();
        (
            inside,
            Route {
                opens_eval_dir: Box::new(move |path: &Path| segments_suffix(&segments_of(path), &w, false)),
                may_lead_to_eval_dir: Box::new(|_: &Path| true),
                route_independent: true,
            },
        )
    } else if let Some(frame) = frame_root.filter(|frame| is_within(dir, frame) || below_frame.is_some()) {
        let here = segments_of(&target::relative(frame, dir));
        let typed_route = match &below_frame {
            None => here.clone(),
            Some(found) => respell(frame, found, &wanted),
        };
        let inside = segments_prefix(&here, &wanted, false) || segments_prefix(&typed_route, &wanted, false);
        let (frame_a, frame_b, dir_a, dir_b, route_a, route_b, w1, w2) = (
            frame.to_path_buf(),
            frame.to_path_buf(),
            dir.to_path_buf(),
            dir.to_path_buf(),
            typed_route.clone(),
            typed_route,
            wanted.clone(),
            wanted.clone(),
        );
        (
            inside,
            Route {
                opens_eval_dir: Box::new(move |path: &Path| {
                    let mut joined = route_a.clone();
                    joined.extend(segments_of(&target::relative(&dir_a, path)));
                    segments_equal(&segments_of(&target::relative(&frame_a, path)), &w1) || segments_equal(&joined, &w1)
                }),
                may_lead_to_eval_dir: Box::new(move |path: &Path| {
                    let mut joined = route_b.clone();
                    joined.extend(segments_of(&target::relative(&dir_b, path)));
                    segments_prefix(&w2, &segments_of(&target::relative(&frame_b, path)), false)
                        || segments_prefix(&w2, &joined, false)
                }),
                route_independent: false,
            },
        )
    } else {
        let folded = cfg!(any(target_os = "macos", windows));
        let inside = segments_suffix(&segments_of(dir), &wanted, folded) || segments_suffix(&segments_of(typed), &wanted, folded);
        let (dir_a, dir_b, w1, w2) = (dir.to_path_buf(), dir.to_path_buf(), wanted.clone(), wanted.clone());
        (
            inside,
            Route {
                opens_eval_dir: Box::new(move |path: &Path| segments_equal(&segments_of(&target::relative(&dir_a, path)), &w1)),
                may_lead_to_eval_dir: Box::new(move |path: &Path| {
                    segments_prefix(&w2, &segments_of(&target::relative(&dir_b, path)), false)
                }),
                route_independent: false,
            },
        )
    };
    let root_real = crate::platform::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let mut walk = Walk {
        route,
        skipped: Vec::new(),
        root_real: root_real.clone(),
        typed_ancestor_reals: ancestor_reals,
        reported: HashSet::new(),
        found_real: HashSet::new(),
        on_route: HashSet::new(),
        listed_at: HashMap::new(),
        deferred_cuts: Vec::new(),
        budget: WALK_BUDGET,
        budget_reported: false,
        case_dirs: BTreeSet::new(),
    };
    scan(dir, &root_real, 0, inside, &mut walk);
    let deferred = std::mem::take(&mut walk.deferred_cuts);
    for (key, cut) in deferred {
        if !walk.listed_at.contains_key(&key) {
            walk.skipped.push(cut);
        }
    }
    (walk.case_dirs.into_iter().collect(), walk.skipped)
}

fn mocks_hold_cases(dir: &Path, name: &str) -> bool {
    if super::vet_repo_path(dir, name, "plugin eval", &[]).is_err() {
        return false;
    }
    let mocks = dir.join(name);
    if CASE_FILES.iter().any(|file| std::fs::symlink_metadata(mocks.join(file)).is_ok()) {
        return true;
    }
    let Ok(entries) = std::fs::read_dir(&mocks) else { return false };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .take(64)
        .any(|entry| std::fs::symlink_metadata(mocks.join(entry.file_name()).join("case.yaml")).is_ok())
}

fn scan(dir: &Path, real: &Path, depth: usize, in_suite: bool, walk: &mut Walk) {
    let reportable = in_suite || !walk.route.route_independent || depth == 0;
    let kind_key = |suite: bool, path: &Path| format!("{}:{}", if suite { "suite" } else { "tree" }, path.display());
    if depth > MAX_DEPTH {
        let message = format!(
            "nested more than {MAX_DEPTH} directories below the target by this route \u{2014} not scanned from here (move the suite higher, or target it directly)"
        );
        if reportable {
            let key = kind_key(in_suite, real);
            if !walk.deferred_cuts.iter().any(|(existing, _)| *existing == key) {
                walk.deferred_cuts.push((key, LoadError { file: dir.to_path_buf(), error: message }));
            }
        } else {
            debug(format!("plugin eval: {}: {message}", display(dir)));
        }
        return;
    }
    let report_here = |walk: &mut Walk, message: String| {
        if reportable {
            walk.skip(real.to_path_buf(), dir, message);
        } else {
            debug(format!("plugin eval: {}: {message}", display(dir)));
        }
    };
    let entries: Vec<std::fs::DirEntry> = match std::fs::read_dir(dir) {
        Ok(entries) => entries.flatten().collect(),
        Err(error) => {
            let code = super::errno_code(&error);
            if code.as_deref() == Some("ENOTDIR") && depth == 0 {
                report_here(walk, "is a file, not a directory or a case file (case.yaml / prompt.md) \u{2014} nothing to scan".into());
                return;
            }
            if absent(&error) {
                return;
            }
            report_here(walk, format!("cannot be read ({}) \u{2014} not scanned", code.as_deref().unwrap_or("unknown error")));
            return;
        }
    };
    let key = kind_key(in_suite, real);
    let listed = walk.listed_at.get(&key).copied();
    if listed.is_none_or(|at| depth < at) {
        walk.listed_at.insert(key.clone(), depth);
    }
    if in_suite
        && entries.iter().any(|entry| {
            !entry.file_type().is_ok_and(|kind| kind.is_dir()) && CASE_FILES.contains(&entry.file_name().to_string_lossy().as_ref())
        })
    {
        if !walk.found_real.insert(real.to_path_buf()) {
            debug(format!("plugin eval: {} is the same case directory as one already found \u{2014} counted once", display(dir)));
            return;
        }
        walk.case_dirs.insert(dir.to_path_buf());
        return;
    }
    if in_suite && depth > 0 && !(walk.route.opens_eval_dir)(dir) {
        debug(format!("plugin eval: {} has no prompt.md or case.yaml \u{2014} not a case; scanning its subdirectories", display(dir)));
    }
    walk.on_route.insert(key.clone());
    for entry in entries {
        let name = entry.file_name().to_string_lossy().into_owned();
        let path = dir.join(&name);
        if name.eq_ignore_ascii_case(".git") || SKIPPED_DIRS.contains(&name.as_str()) {
            if name == "mocks"
                && in_suite
                && case::entry_kind(&entry, &path, EntryKind::Unknown) == EntryKind::Dir
                && mocks_hold_cases(dir, &name)
            {
                walk.skip(path.clone(), &path, "mocks/ is reserved for mock responders \u{2014} cases placed there (or in a case group by that name) are not run, and their files would be read as mock responders; rename the directory".into());
            }
            continue;
        }
        let mut kind = case::entry_kind(&entry, &path, EntryKind::Unknown);
        let link_key = real.join(&name);
        if kind == EntryKind::Unknown {
            let message = format!("{name} could not be examined (its type is unknown and it cannot be stat'ed) \u{2014} not scanned");
            if in_suite || (walk.route.opens_eval_dir)(&path) || (!walk.route.route_independent && (walk.route.may_lead_to_eval_dir)(&path)) {
                walk.skip(link_key, &path, message);
            } else {
                debug(format!("plugin eval: {}: {message}", display(&path)));
            }
            continue;
        }
        let mut child_real = real.join(&name);
        let child_in_suite = in_suite || (walk.route.opens_eval_dir)(&path);
        if kind == EntryKind::Symlink {
            let loud = in_suite
                || (walk.route.opens_eval_dir)(&path)
                || (!walk.route.route_independent && (walk.route.may_lead_to_eval_dir)(&path));
            let report = |walk: &mut Walk, message: String| {
                if loud {
                    walk.skip(link_key.clone(), &path, message);
                } else {
                    debug(format!("plugin eval: {}: {message}", display(&path)));
                }
            };
            if let Err(error) = super::vet_repo_path(dir, &name, "plugin eval", &[]) {
                report(walk, error.message);
                continue;
            }
            let meta = match std::fs::metadata(&path) {
                Ok(meta) => meta,
                Err(error) => {
                    let what = if super::is_missing(&error) {
                        "does not exist".to_string()
                    } else {
                        format!("cannot be read ({})", super::errno_code(&error).as_deref().unwrap_or("unknown error"))
                    };
                    report(walk, format!("{name} is a symbolic link whose target {what} \u{2014} skipped"));
                    continue;
                }
            };
            kind = if meta.is_dir() { EntryKind::Dir } else { EntryKind::Other };
            if kind == EntryKind::Dir {
                let Ok(target) = crate::platform::canonicalize(&path) else {
                    report(walk, format!("{name} is a symbolic link whose target could not be resolved \u{2014} not followed"));
                    continue;
                };
                child_real = target;
                if child_real == real || strictly_inside(&child_real, real) {
                    report(walk, format!("{name} is a symbolic link to its own directory or one above it \u{2014} not followed"));
                    continue;
                }
                if child_real == walk.root_real
                    || walk.typed_ancestor_reals.iter().any(|up| child_real == *up || strictly_inside(&child_real, up))
                    || strictly_inside(&child_real, &walk.root_real)
                {
                    report(walk, format!("{name} is a symbolic link to the directory under test or one above it \u{2014} not followed"));
                    continue;
                }
                if (child_in_suite || walk.route.route_independent) && walk.on_route.contains(&kind_key(child_in_suite, &child_real)) {
                    debug(format!("plugin eval: {} links back into a directory on the current route \u{2014} not followed again", display(&path)));
                    continue;
                }
            }
        }
        if kind != EntryKind::Dir {
            continue;
        }
        if !child_in_suite && !(walk.route.may_lead_to_eval_dir)(&path) {
            continue;
        }
        if super::is_automount_map_dir(&child_real.to_string_lossy()) || super::is_automount_map_dir(&path.to_string_lossy()) {
            let message = format!("{name} is an automounter map directory \u{2014} not scanned (listing it would reach network hosts)");
            if child_in_suite || !walk.route.route_independent {
                walk.skip(link_key, &path, message);
            } else {
                debug(format!("plugin eval: {}: {message}", display(&path)));
            }
            continue;
        }
        if child_in_suite || walk.route.route_independent {
            if let Some(at) = walk.listed_at.get(&kind_key(child_in_suite, &child_real)) {
                if *at <= depth + 1 {
                    debug(format!(
                        "plugin eval: {} was already listed by another route at this depth or shallower \u{2014} not walked again",
                        display(&path)
                    ));
                    continue;
                }
            }
        }
        if walk.budget == 0 {
            if !walk.budget_reported {
                walk.budget_reported = true;
                walk.skipped.push(LoadError {
                    file: path.clone(),
                    error: format!(
                        "the tree under the target has more than {WALK_BUDGET} directories to walk (links can inflate it) \u{2014} the rest was not scanned"
                    ),
                });
            }
            continue;
        }
        walk.budget -= 1;
        scan(&path, &child_real, depth + 1, child_in_suite, walk);
    }
    walk.on_route.remove(&key);
}

pub(crate) fn glob_matches(glob: &str, name: &str) -> bool {
    let mut pattern = String::from("^");
    for ch in glob.chars() {
        match ch {
            '*' => pattern.push_str(".*"),
            '?' => pattern.push('.'),
            '.' | '+' | '^' | '$' | '{' | '}' | '(' | ')' | '|' | '[' | ']' | '\\' => {
                pattern.push('\\');
                pattern.push(ch);
            }
            other => pattern.push(other),
        }
    }
    pattern.push('$');
    regex::Regex::new(&format!("(?s){pattern}")).is_ok_and(|re| re.is_match(name))
}

fn passes(name: &str, tags: &[String], filters: &Filters) -> bool {
    if let Some(glob) = &filters.case_glob {
        if !glob.is_empty() && !glob_matches(glob, name) {
            return false;
        }
    }
    if let Some(wanted) = &filters.tags {
        if !wanted.is_empty() && !wanted.iter().any(|tag| tags.contains(tag)) {
            return false;
        }
    }
    true
}

pub(crate) fn discover(
    root_path: &str,
    filters: &Filters,
    opts: &DiscoverOptions,
    ctx: &mut TrustCtx,
) -> Result<Discovered, Refusal> {
    let cwd = super::cwd();
    if !opts.target_screened {
        super::vet_repo_path(&cwd, root_path, "target", &[])?;
    }
    let typed = super::resolve_lexically(&cwd, root_path);
    let real = match resolve_case_path(&typed) {
        Ok(real) => real,
        Err(error) => return unreadable_target(&typed, &error),
    };
    if !opts.consent_decided && !is_case_file(&real) && ctx.consent_root.is_none() {
        ctx.consent_root = Some(real.clone());
    }
    let scanned = if is_case_file(&typed) { typed.parent().unwrap_or(&typed).to_path_buf() } else { typed.clone() };
    let ancestor_reals = match ancestry(&scanned) {
        Ancestry::Ok(reals) => reals,
        Ancestry::Climb(segment) => {
            return Ok(Discovered {
                root: typed,
                errors: vec![LoadError {
                    error: format!(
                        "{} is a symbolic link to its own parent directory or one above it \u{2014} refusing to treat that as the suite",
                        display(Path::new(&base_name(&segment)))
                    ),
                    file: segment,
                }],
                ..Default::default()
            })
        }
        Ancestry::Unexaminable { segment, code } => {
            return Ok(Discovered {
                root: typed,
                errors: vec![LoadError {
                    error: format!(
                        "{} could not be examined ({code}) \u{2014} refusing to treat that as the suite",
                        display(Path::new(&base_name(&segment)))
                    ),
                    file: segment,
                }],
                ..Default::default()
            })
        }
    };
    let frame = opts.frame_root.as_deref();
    let mut root;
    let mut adopted = true;
    let mut outside_frame: Option<PathBuf> = None;
    if is_case_file(&real) {
        let dir = real.parent().unwrap_or(&real).to_path_buf();
        let found = match frame {
            Some(frame) if is_within(&dir, frame) => Some(frame.to_path_buf()),
            _ if opts.adoption_decided => None,
            _ => enclosing_verdict(&dir, ctx, Mode::Tree).adopted,
        };
        adopted = found.is_some();
        if found.is_none() {
            if let Some(frame) = frame.filter(|frame| !is_within(&dir, frame)) {
                outside_frame = Some(frame.to_path_buf());
            }
        }
        root = found.unwrap_or(dir);
    } else if let Some(frame) = frame.filter(|frame| real != *frame && is_within(&real, frame)) {
        root = frame.to_path_buf();
    } else {
        root = real.clone();
        if let Some(frame) = frame.filter(|frame| real != *frame && !is_within(&real, frame)) {
            outside_frame = Some(frame.to_path_buf());
        }
    }
    let segments = &opts.eval_dir_segments;
    let mut suite: Option<PathBuf> = None;
    if let Some(frame) = outside_frame.as_deref().filter(|_| !segments.is_empty()) {
        let typed_dir = if is_case_file(Path::new(root_path)) { typed.parent().unwrap_or(&typed).to_path_buf() } else { typed.clone() };
        let respelled = segments_below(frame, &typed_dir).map(|below| respell(frame, &below, segments));
        if let Some(route) = respelled.filter(|route| segments_prefix(route, segments, false) || segments_prefix(segments, route, false)) {
            let _ = route;
            if let Some(found) = real_eval_dir(frame, segments) {
                if !is_within(frame, &found) && (is_within(&found, &real) || is_within(&real, &found)) {
                    if root != found && is_within(&root, &found) {
                        root = found.clone();
                        adopted = false;
                    }
                    suite = Some(found);
                }
            }
        }
    }
    let (dirs, skipped) = case_dirs(&real, segments, frame, &typed, ancestor_reals);
    let mut cases = Vec::new();
    let mut errors = skipped;
    for dir in dirs {
        let yaml_path = dir.join("case.yaml");
        match load_case(&dir, &yaml_path, &root, filters, ctx, adopted, outside_frame.as_deref(), segments) {
            Ok(Some(found)) => cases.push(found),
            Ok(None) => {}
            Err(error) => errors.push(error),
        }
    }
    Ok(Discovered { cases, errors, root, suite })
}

fn unreadable_target(typed: &Path, error: &std::io::Error) -> Result<Discovered, Refusal> {
    if super::is_missing(error) || super::is_access_error(error) {
        let message = if super::is_missing(error) {
            "no such file or directory (or not readable)".to_string()
        } else {
            format!("cannot be read ({})", super::errno_code(error).as_deref().unwrap_or("unknown error"))
        };
        return Ok(Discovered {
            root: typed.to_path_buf(),
            errors: vec![LoadError { file: typed.to_path_buf(), error: message }],
            ..Default::default()
        });
    }
    Err(Refusal::plain(super::io_message(error, "realpath", typed)))
}

#[allow(clippy::too_many_arguments)]
fn load_case(
    dir: &Path,
    yaml_path: &Path,
    root: &Path,
    filters: &Filters,
    ctx: &mut TrustCtx,
    adopted: bool,
    outside_frame: Option<&Path>,
    segments: &[String],
) -> Result<Option<Case>, LoadError> {
    let failed = |file: &Path, error: String| LoadError { file: file.to_path_buf(), error };
    let yaml = case::read_case_yaml(yaml_path);
    let prose = case::read_prose(dir);
    let (yaml, prose) = match (yaml, prose) {
        (Ok(yaml), Ok(prose)) => (yaml, prose),
        (Err(error), _) | (_, Err(error)) => return Err(failed(dir, error.message)),
    };
    let source = match (&prose, &yaml) {
        (Some(_), Some(_)) => CaseSource::Mixed,
        (Some(_), None) => CaseSource::Prose,
        _ => CaseSource::CaseYaml,
    };
    let had_yaml = yaml.is_some();
    let merged = match prose {
        Some(prose) => Some(case::merge_prose(yaml, prose, dir)),
        None => yaml,
    };
    let name = match &merged {
        None => Some(base_name(dir)),
        Some(map) => map.get("name").and_then(serde_json::Value::as_str).filter(|name| !name.is_empty()).map(str::to_string),
    };
    let tags: Option<Vec<String>> = match merged.as_ref().and_then(|map| map.get("tags")) {
        None => Some(Vec::new()),
        Some(serde_json::Value::Array(items)) if items.iter().all(serde_json::Value::is_string) => {
            Some(items.iter().filter_map(serde_json::Value::as_str).map(str::to_string).collect())
        }
        Some(_) => None,
    };
    if let (Some(name), Some(tags)) = (&name, &tags) {
        if !passes(name, tags, filters) {
            return Ok(None);
        }
    }
    let Some(merged) = merged else {
        return Err(failed(
            dir,
            "no case definition: case.yaml and prompt.md are empty or missing here (write the user prompt to test in prompt.md, or define the case in case.yaml)".into(),
        ));
    };
    let def = case::validate(&merged).map_err(|error| failed(if had_yaml { yaml_path } else { dir }, error))?;
    bind_case(def, yaml_path, root, source, ctx, adopted, outside_frame, segments).map(Some).map_err(|error| failed(dir, error.message))
}

fn nearest_refused(name: &str, plugin: &Path, ctx: &TrustCtx) -> String {
    format!(
        "case {}: the nearest plugin, {}, is not loaded: {} (fix its ownership/modes, or name that plugin directory itself as the target).",
        quote_name(name),
        display(plugin),
        trust::reason(plugin, ctx)
    )
}

#[allow(clippy::too_many_arguments)]
fn bind_case(
    def: case::CaseDef,
    case_file: &Path,
    root: &Path,
    source: CaseSource,
    ctx: &mut TrustCtx,
    root_adopted: bool,
    outside_frame: Option<&Path>,
    segments: &[String],
) -> Result<Case, Refusal> {
    let case_dir = case_file.parent().unwrap_or(case_file).to_path_buf();
    let found = nearest_marked(&case_dir, Some(root), ctx, 32);
    if let Some(nearest) = &found.nearest {
        if !(root_adopted && nearest == root) && !trust::owned_by_user(nearest, ctx, Mode::Core) {
            return Err(Refusal::new(
                nearest_refused(&def.name, nearest, ctx),
                "plugin eval: case inside an untrusted plugin/skill folder refused",
            ));
        }
    }
    let shown = quote_name(&def.name);
    let plugin_dirs: Vec<PathBuf> = match def.plugins.as_ref().filter(|plugins| !plugins.is_empty()) {
        Some(plugins) => {
            let mut dirs = Vec::new();
            for entry in plugins {
                let joined = if Path::new(entry).is_absolute() { PathBuf::from(entry) } else { super::resolve_lexically(&case_dir, entry) };
                super::vet_repo_path(&case_dir, entry, &format!("case {shown}: plugins entry"), &[])?;
                let real = match crate::platform::canonicalize(&joined) {
                    Ok(real) => real,
                    Err(error) => {
                        let code = super::errno_code(&error);
                        let dangling = code.as_deref() == Some("ENOENT")
                            && std::fs::symlink_metadata(&joined).is_ok_and(|meta| meta.file_type().is_symlink());
                        let entry_shown = quote_name(entry);
                        let message = if dangling {
                            format!("case {shown}: plugins entry {entry_shown} is a symbolic link whose target does not exist")
                        } else if matches!(code.as_deref(), Some("ENOENT" | "ENOTDIR")) {
                            format!("case {shown}: plugins entry {entry_shown} does not exist")
                        } else {
                            format!(
                                "case {shown}: plugins entry {entry_shown} is unreadable ({})",
                                code.as_deref().unwrap_or("unknown error")
                            )
                        };
                        return Err(Refusal::new(message, "plugin eval: plugins entry absent or unreadable"));
                    }
                };
                let in_frame = outside_frame.is_some_and(|frame| real == frame || is_within(&real, frame));
                if !is_within(&real, root) && !in_frame {
                    return Err(Refusal::plain(format!(
                        "case {shown}: plugins entry {} resolves to {}, outside the containment root {} (the enclosing plugin for a target inside one you control, else the directory you ran 'claude plugin eval' against). Only plugins under it can be loaded from case.yaml.",
                        quote_name(entry),
                        display(&real),
                        display(root)
                    )));
                }
                if !(root_adopted && real == root)
                    && outside_frame != Some(real.as_path())
                    && !trust::owned_by_user(&real, ctx, Mode::Tree)
                {
                    return Err(Refusal::new(
                        format!(
                            "case {shown}: plugins entry {} resolves to {}, which is not loaded: {}.",
                            quote_name(entry),
                            display(&real),
                            trust::reason(&real, ctx)
                        ),
                        "plugin eval: untrusted plugins entry refused",
                    ));
                }
                dirs.push(real);
            }
            dirs
        }
        None => {
            let by_manifest = found.by_manifest;
            if let Some(marked) = &by_manifest {
                if !(root_adopted && marked == root) && !trust::owned_by_user(marked, ctx, Mode::Tree) {
                    return Err(Refusal::new(
                        nearest_refused(&def.name, marked, ctx),
                        "plugin eval: untrusted auto-detected plugin refused",
                    ));
                }
            }
            match (by_manifest, outside_frame) {
                (Some(marked), _) => vec![marked],
                (None, Some(frame)) => vec![frame.to_path_buf()],
                (None, None) => Vec::new(),
            }
        }
    };
    let case::CaseDef { schema_version, name, description, tags, plugins, context, execution, runs, graders, expected_outcome } = def;
    Ok(Case {
        schema_version,
        name,
        description,
        tags,
        plugins,
        context,
        execution,
        runs,
        graders,
        expected_outcome,
        case_file: case_file.to_path_buf(),
        case_dir,
        case_source: source,
        plugin_dirs_under_test: plugin_dirs.clone(),
        plugin_dirs,
        eval_dir_segments: segments.to_vec(),
    })
}

pub(crate) fn warn_duplicate_names(cases: &[Case], on_line: &dyn Fn(&str)) {
    let mut by_name: Vec<(&str, Vec<String>)> = Vec::new();
    for found in cases {
        let dir = found.case_dir.display().to_string();
        match by_name.iter_mut().find(|(name, _)| *name == found.name) {
            Some((_, dirs)) => dirs.push(dir),
            None => by_name.push((&found.name, vec![dir])),
        }
    }
    for (name, dirs) in by_name {
        if dirs.len() > 1 {
            on_line(&one_line(&format!(
                "\u{26a0} {} cases share the name \"{name}\" ({}); the report and --case filter cannot distinguish them",
                dirs.len(),
                dirs.join(", ")
            )));
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PluginIdentity {
    pub(crate) name: String,
    pub(crate) version: Option<String>,
    pub(crate) path: PathBuf,
    pub(crate) problem: Option<PluginProblem>,
    pub(crate) problem_detail: Option<String>,
}

fn climbs_after_descending(target: &str) -> bool {
    let mut descended = false;
    for part in target.replace('\\', "/").split('/') {
        if part == ".." {
            if descended {
                return true;
            }
        } else if !part.is_empty() && part != "." {
            descended = true;
        }
    }
    false
}

fn link_escape(dir: &Path, rel: &str, tree: &Path, hops: &mut i32, linked: &mut bool) -> Option<String> {
    let parts: Vec<&str> = rel.split('/').collect();
    let mut at = dir.to_path_buf();
    for (index, part) in parts.iter().enumerate() {
        at.push(part);
        let target = match std::fs::symlink_metadata(&at) {
            Ok(meta) if !meta.file_type().is_symlink() => continue,
            Ok(_) => {
                *linked = true;
                match std::fs::read_link(&at) {
                    Ok(target) => target.to_string_lossy().into_owned(),
                    Err(_) => return Some(UNINSPECTABLE.into()),
                }
            }
            Err(error) => return if absent(&error) { None } else { Some(UNINSPECTABLE.into()) },
        };
        if climbs_after_descending(&target) {
            return Some(UNINSPECTABLE.into());
        }
        if target.starts_with("//") || target.starts_with("\\\\") {
            return Some("a network share path".into());
        }
        let resolved = super::resolve_lexically(at.parent().unwrap_or(dir), &target);
        if is_within(&resolved, tree) {
            *hops -= 1;
            if *hops < 0 {
                return Some(UNINSPECTABLE.into());
            }
            let inner = target::relative(tree, &resolved).to_string_lossy().into_owned();
            let mut ignored = false;
            if !inner.is_empty() {
                if let Some(found) = link_escape(tree, &inner, tree, hops, &mut ignored) {
                    return Some(found);
                }
            }
            if index != parts.len() - 1 {
                return Some(UNINSPECTABLE.into());
            }
            continue;
        }
        let text = resolved.to_string_lossy();
        if text.starts_with("//") {
            return Some("a network share path".into());
        }
        return Some(if super::is_automounter_path(&text) { "an automounter path".into() } else { LEAVES_TREE.into() });
    }
    None
}

pub(crate) fn plugin_identities(dirs: &[PathBuf], root: &Path, frame_root: Option<&Path>) -> Vec<PluginIdentity> {
    let manifest_rel = ".claude-plugin/plugin.json";
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for dir in dirs {
        if !seen.insert(dir.clone()) {
            continue;
        }
        let tree = match frame_root {
            Some(frame) if !is_within(dir, root) && is_within(dir, frame) => frame,
            _ => root,
        };
        let name = base_name(dir);
        let archive = name.to_lowercase().ends_with(".zip");
        let mut problem: Option<String> = None;
        let mut manifest_missing = false;
        if !archive {
            let mut hops = 16;
            let mut linked = false;
            let manifest = dir.join(manifest_rel);
            match link_escape(dir, manifest_rel, tree, &mut hops, &mut linked) {
                Some(found) if found == UNINSPECTABLE => {
                    problem = Some(format!("{manifest_rel} is reached through a component that could not be inspected \u{2014} not resolved or read here"))
                }
                Some(found) if found == LEAVES_TREE => {
                    problem = Some(format!("{manifest_rel} is reached through a symbolic link that leaves the tree \u{2014} not resolved or read here"))
                }
                Some(host) => {
                    problem = Some(format!("{manifest_rel} is reached through a symbolic link naming another host ({host}) \u{2014} not resolved or read here"))
                }
                None => match crate::platform::canonicalize(&manifest) {
                    Err(error) if absent(&error) && linked => {
                        problem = Some(format!("{manifest_rel} is reached through a symbolic link that does not resolve to a file in the tree \u{2014} not read here"))
                    }
                    Err(error) if absent(&error) => manifest_missing = true,
                    Err(error) => problem = Some(format!("{manifest_rel}: {} \u{2014} not read here", super::io_message(&error, "realpath", &manifest))),
                    Ok(real) if !is_within(&real, tree) => {
                        problem = Some(format!("{manifest_rel} resolves outside the eval tree through a symbolic link \u{2014} not read here"))
                    }
                    Ok(real) => match std::fs::symlink_metadata(&real) {
                        Err(error) => problem = Some(format!("{manifest_rel}: {} \u{2014} not read here", super::io_message(&error, "lstat", &real))),
                        Ok(meta) if !meta.is_file() => problem = Some(format!("{manifest_rel} is not a regular file \u{2014} not read here")),
                        Ok(meta) if meta.len() > 1_048_576 => {
                            problem = Some(format!("{manifest_rel} is {} bytes, over the 1048576-byte cap \u{2014} not read here", meta.len()))
                        }
                        Ok(_) => {}
                    },
                },
            }
        }
        if archive || (problem.is_none() && manifest_missing) {
            let is_dir = std::fs::symlink_metadata(dir).ok().map(|meta| meta.is_dir());
            if archive {
                out.push(if is_dir == Some(true) {
                    PluginIdentity { name, version: None, path: dir.clone(), problem: Some(PluginProblem::WillNotLoad), problem_detail: Some("a directory whose name ends in .zip \u{2014} the child treats that name as an archive and fails to load it; rename the directory".into()) }
                } else {
                    PluginIdentity { name, version: None, path: dir.clone(), problem: Some(PluginProblem::ArchiveNotProbed), problem_detail: None }
                });
                continue;
            }
            if is_dir == Some(false) {
                out.push(PluginIdentity {
                    name,
                    version: None,
                    path: dir.clone(),
                    problem: Some(PluginProblem::WillNotLoad),
                    problem_detail: Some("not a directory or .zip archive \u{2014} the child loads it as an empty plugin".into()),
                });
                continue;
            }
        }
        if let Some(detail) = problem {
            out.push(PluginIdentity { name, version: None, path: dir.clone(), problem: Some(PluginProblem::IdentityUnverified), problem_detail: Some(detail) });
            continue;
        }
        out.push(manifest_identity(dir, name));
    }
    out
}

fn manifest_identity(dir: &Path, fallback: String) -> PluginIdentity {
    let unverified = |detail: String, problem: PluginProblem| PluginIdentity {
        name: fallback.clone(),
        version: None,
        path: dir.to_path_buf(),
        problem: Some(problem),
        problem_detail: Some(detail),
    };
    match target::read_manifest(dir) {
        target::ManifestRead::Absent => {
            PluginIdentity { name: fallback.clone(), version: None, path: dir.to_path_buf(), problem: None, problem_detail: None }
        }
        target::ManifestRead::Oversize { reason, .. } => unverified(reason, PluginProblem::IdentityUnverified),
        target::ManifestRead::Broken { manifest_path, reason } => unverified(
            format!("Plugin {fallback} has an invalid manifest file at {}.\n\nJSON parse error: {reason}", manifest_path.display()),
            PluginProblem::ManifestInvalid,
        ),
        target::ManifestRead::Ok { manifest_path, raw } => {
            let Some(name) = raw.get("name").and_then(serde_json::Value::as_str).filter(|name| !name.is_empty()) else {
                return unverified(
                    format!(
                        "Plugin {fallback} has an invalid manifest file at {}.\n\nValidation errors: name: Required",
                        manifest_path.display()
                    ),
                    PluginProblem::ManifestInvalid,
                );
            };
            PluginIdentity {
                name: name.to_string(),
                version: raw.get("version").and_then(serde_json::Value::as_str).map(str::to_string),
                path: dir.to_path_buf(),
                problem: (raw.get("defaultEnabled") == Some(&serde_json::Value::Bool(false))).then_some(PluginProblem::DisabledByDefault),
                problem_detail: None,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("evala-discover-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn suite(name: &str) -> PathBuf {
        let root = scratch(name);
        write(&root.join(".claude-plugin/plugin.json"), "{\"name\":\"demo\",\"version\":\"1.2.0\"}");
        write(&root.join("evals/a-hello/prompt.md"), "Say hello.\n");
        write(&root.join("evals/a-hello/graders/greets.md"), "---\ntype: regex\n---\nhello\n");
        write(
            &root.join("evals/b-tagged/case.yaml"),
            "schema_version: \"1.0\"\nname: b-tagged\ntags: [slow]\nexecution: {prompt: Do it}\ngraders: [{type: llm, name: ok, criteria: done}]\n",
        );
        write(&root.join("evals/c-empty/case.yaml"), "");
        write(&root.join("evals/mocks/srv/case.yaml"), "schema_version: \"1\"\n");
        root
    }

    fn run(root: &Path, filters: Filters) -> Discovered {
        let mut ctx = TrustCtx::new();
        discover(&root.to_string_lossy(), &filters, &DiscoverOptions::default(), &mut ctx).unwrap()
    }

    #[test]
    fn finds_prose_and_yaml_cases_under_evals() {
        let root = suite("finds");
        let found = run(&root, Filters::default());
        let names: Vec<&str> = found.cases.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, vec!["a-hello", "b-tagged"]);
        assert_eq!(found.root, root);
        assert_eq!(found.cases[0].case_source, CaseSource::Prose);
        assert_eq!(found.cases[0].case_file, root.join("evals/a-hello/case.yaml"));
        assert_eq!(found.cases[0].plugin_dirs, vec![root.clone()]);
        assert_eq!(found.cases[1].case_source, CaseSource::CaseYaml);
        let errors: Vec<(PathBuf, String)> = found.errors.iter().map(|e| (e.file.clone(), e.error.clone())).collect();
        assert!(errors.contains(&(
            root.join("evals/mocks"),
            "mocks/ is reserved for mock responders \u{2014} cases placed there (or in a case group by that name) are not run, and their files would be read as mock responders; rename the directory".into()
        )), "{errors:?}");
        assert!(errors.contains(&(
            root.join("evals/c-empty"),
            "no case definition: case.yaml and prompt.md are empty or missing here (write the user prompt to test in prompt.md, or define the case in case.yaml)".into()
        )), "{errors:?}");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn case_glob_and_tags_filter_before_validation() {
        let root = suite("filters");
        let by_glob = run(&root, Filters { case_glob: Some("a-*".into()), tags: None });
        assert_eq!(by_glob.cases.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["a-hello"]);
        let by_tag = run(&root, Filters { case_glob: None, tags: Some(vec!["slow".into()]) });
        assert_eq!(by_tag.cases.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), vec!["b-tagged"]);
        assert!(glob_matches("a?c", "abc") && !glob_matches("a?c", "abbc") && glob_matches("x.y*", "x.yz") && !glob_matches("x.y", "xzy"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_missing_target_is_a_load_error() {
        let root = scratch("missing");
        let gone = root.join("nope");
        let found = run(&gone, Filters::default());
        assert!(found.cases.is_empty());
        assert_eq!(found.errors, vec![LoadError { file: gone, error: "no such file or directory (or not readable)".into() }]);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn invalid_case_yaml_reports_against_the_yaml_file() {
        let root = scratch("invalid");
        write(&root.join("evals/x/case.yaml"), "schema_version: \"9\"\nname: x\n");
        let found = run(&root, Filters::default());
        assert_eq!(
            found.errors,
            vec![LoadError {
                file: root.join("evals/x/case.yaml"),
                error: "schema_version \"9\" requires a newer Claude Code (this binary supports up to 1.x)".into()
            }]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn plugin_identities_read_the_manifest() {
        let root = suite("identity");
        let found = plugin_identities(&[root.clone(), root.clone()], &root, None);
        assert_eq!(
            found,
            vec![PluginIdentity { name: "demo".into(), version: Some("1.2.0".into()), path: root.clone(), problem: None, problem_detail: None }]
        );
        let file = root.join("not-a-dir");
        write(&file, "x");
        let found = plugin_identities(&[file.clone()], &root, None);
        assert_eq!(found[0].problem, Some(PluginProblem::WillNotLoad));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn duplicate_names_are_warned_once_per_name() {
        let root = scratch("dupes");
        write(&root.join("evals/one/case.yaml"), "schema_version: \"1\"\nname: same\nexecution: {prompt: hi}\ngraders: [{type: llm, name: g, criteria: c}]\n");
        write(&root.join("evals/two/case.yaml"), "schema_version: \"1\"\nname: same\nexecution: {prompt: hi}\ngraders: [{type: llm, name: g, criteria: c}]\n");
        let found = run(&root, Filters::default());
        let lines = std::cell::RefCell::new(Vec::new());
        warn_duplicate_names(&found.cases, &|line| lines.borrow_mut().push(line.to_string()));
        assert_eq!(
            lines.into_inner(),
            vec![format!(
                "\u{26a0} 2 cases share the name \"same\" ({}, {}); the report and --case filter cannot distinguish them",
                root.join("evals").join("one").display(),
                root.join("evals").join("two").display()
            )]
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
