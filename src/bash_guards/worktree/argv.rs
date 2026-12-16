use crate::bash_ast::analyze::{CMDSUB, TRACKED, UNCERTAIN};
use crate::bash_ast::jsre::{lre, re, Re};

use super::gate;
use super::paths::base_name;

pub fn has_placeholder(e: &str) -> bool {
    e.contains(CMDSUB) || e.contains(TRACKED) || e.contains(UNCERTAIN)
}

fn after_leading_placeholder(e: &str) -> Option<&str> {
    [CMDSUB, TRACKED, UNCERTAIN].into_iter().find(|p| e.starts_with(p)).map(|p| &e[p.len()..])
}

fn before_placeholder(e: &str) -> &str {
    let cut = [CMDSUB, TRACKED, UNCERTAIN].iter().filter_map(|p| e.find(p)).min().unwrap_or(e.len());
    &e[..cut]
}

pub fn show(e: &str) -> String {
    e.replace(CMDSUB, "$(\u{2026})").replace(TRACKED, "${\u{2026}}")
}

pub fn without_placeholders(e: &str) -> String {
    e.replace(CMDSUB, "").replace(TRACKED, "")
}

pub fn glob_index(e: &str) -> Option<usize> {
    let bytes = e.as_bytes();
    for (n, &c) in bytes.iter().enumerate() {
        if c == b'*' || c == b'?' {
            return Some(n);
        }
        if c == b'[' && e[n + 1..].contains(']') {
            return Some(n);
        }
    }
    None
}

fn before(e: &str, sep: &str) -> String {
    e.find(sep).map_or(e, |i| &e[..i]).to_string()
}

fn count<T>(items: &[T], f: impl Fn(&T) -> bool) -> usize {
    items.iter().filter(|x| f(x)).count()
}

fn at(e: &[String], i: usize) -> &str {
    e.get(i).map_or("", String::as_str)
}

lre!(pub(super) git_name_re, r"^git(?:\.exe|\.real|-[a-z][\w~-]*(?:\.exe)?)?$", "i");
pub fn is_git(word: &str) -> bool {
    git_name_re().is_match(&base_name(word))
}

pub fn internal_helper(e: &str) -> bool {
    lre!(pub(super) helper_re, r"^[a-z\d-]+$");
    let o = strip_exe(&e.to_lowercase());
    o.contains("--") && helper_re().is_match(&o) && o != "fsmonitor--daemon"
}

fn strip_exe(e: &str) -> String {
    let mut s = e;
    while let Some(t) = s.strip_suffix(".exe") {
        s = t;
    }
    s.to_string()
}

fn lower_name(e: &str) -> String {
    strip_exe(&e.to_lowercase())
}

const GATE_MASTER: &str = "tengu_level_meadow";
fn gate_a() -> bool {
    gate("tengu_gentle_harbor")
}
fn gate_dapper() -> bool {
    gate("tengu_dapper_deer")
}
fn gate_bisect() -> bool {
    gate("tengu_mellow_platypus")
}
pub fn gate_maintenance() -> bool {
    gate("tengu_buzzing_emerson")
}
fn gate_runtime_words() -> bool {
    gate("tengu_golden_panda")
}
pub fn gate_init() -> bool {
    gate("tengu_zesty_muffin")
}
pub fn master_gate() -> bool {
    gate(GATE_MASTER)
}
pub fn gate_rsync() -> bool {
    gate("tengu_enchanted_pebble")
}
pub fn gate_assigned_value() -> bool {
    gate("tengu_snazzy_prism")
}
pub fn gate_declarations() -> bool {
    gate("tengu_recursive_glade")
}

#[derive(Clone, Debug)]
pub struct W {
    pub text: String,
    pub runtime: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Detail {
    pub detail: String,
    pub remedy: String,
}

fn detail(d: impl Into<String>, r: impl Into<String>) -> Detail {
    Detail { detail: d.into(), remedy: r.into() }
}

const M_REMEDY: &str = "To change this worktree's own branch use git commit, git reset or git rebase; to make another, or to keep a commit, git branch <new-branch> <commit>. Finished work can stay on this worktree's branch. Leave the user's branches as they are, even to undo a mistake.";

fn moves_branch() -> Detail {
    detail(", which can move or delete what the user's own checkout shares, the branch it is on among them", M_REMEDY)
}

fn verb_check(e: &[W], safe: &Re, changes: &str, remedy: &str) -> Option<Detail> {
    let a = e.iter().find(|u| u.runtime || !u.text.starts_with('-'))?;
    if a.runtime || !safe.is_match(&a.text) {
        let verb = if a.runtime { "with a verb filled in only as the command runs".to_string() } else { a.text.clone() };
        return Some(detail(format!(" {verb}, which can change {changes}"), remedy));
    }
    None
}

lre!(pub(super) worktree_safe_re, r"^(?:add|list|lock|prune|remove|unlock)$");
lre!(pub(super) refs_safe_re, r"^(?:exists|list|optimize|verify)$");
lre!(pub(super) reflog_safe_re, r"^(?!(?:delete|drop|expire|write)$)");
lre!(pub(super) update_ref_opt_re, r"^(?:-[dm]|--(?:no-)?deref|--create-reflog)$");
lre!(pub(super) update_ref_ok_re, r"^refs\/(?:bisect|rewritten|worktree)\/[^*?\[{]+$");
lre!(pub(super) head_ref_re, r"^[A-Z_]*HEAD$");
lre!(pub(super) filter_repo_re, r"^-(?!-(?:analyze|version)$)");
lre!(pub(super) history_verb_re, r"^(?:drop|fixup|reword|split)$");
lre!(pub(super) symbolic_ok_re, r"^(?:[^-].*|-q|--quiet|--short|--no-recurse)?$", "s");
lre!(pub(super) replace_ok_re, r"^(?:[^-].*|-l|--list|--format=.*)?$", "s");
lre!(pub(super) list_opt_re, r"^(?:-l|--list)$");

fn catalog(name: &str, e: &[W]) -> Option<Option<Detail>> {
    Some(match name {
        "for-each-repo" => (!e.is_empty()).then(|| detail(", which runs git in whatever repositories a setting lists", "Run the git command itself, in this worktree.")),
        "worktree" => verb_check(e, worktree_safe_re(), "where the repository's worktrees are", "git worktree add works here, for a path under this worktree or in a scratch directory."),
        "fast-import" => Some(moves_branch()),
        "filter-branch" => (!e.is_empty()).then(moves_branch),
        "filter-repo" => e.iter().any(|t| t.runtime || filter_repo_re().is_match(&t.text)).then(moves_branch),
        "history" => e.iter().any(|t| history_verb_re().is_match(if t.runtime { "split" } else { &t.text })).then(moves_branch),
        "replay" => (!e.is_empty()).then(moves_branch),
        "update-ref" => {
            let mut t = 0;
            while update_ref_opt_re().is_match(e.get(t).map_or("", |w| w.text.as_str())) {
                t += if e.get(t).is_some_and(|w| w.text == "-m") { 2 } else { 1 };
            }
            let n = e.get(t);
            let fine = e.is_empty()
                || n.is_some_and(|n| {
                    !e.iter().take(t).any(|r| r.runtime) && (update_ref_ok_re().is_match(&n.text) || (!n.runtime && head_ref_re().is_match(&n.text)))
                });
            (!fine).then(moves_branch)
        }
        "refs" => verb_check(e, refs_safe_re(), "the branch the user's own checkout is on", M_REMEDY),
        "symbolic-ref" => (e.iter().any(|t| t.runtime) || count(e, |t| !t.text.starts_with('-')) > 1 || !e.iter().all(|t| symbolic_ok_re().is_match(&t.text)))
            .then(|| detail(" in a form that can make the user's branch follow another, or put this worktree on it", "To read a ref, name it and pass no option but --short or -q. To change branch, use git switch.")),
        "replace" => (e.iter().any(|t| t.runtime) || count(e, |t| !t.text.starts_with('-')) > count(e, |t| list_opt_re().is_match(&t.text)) || !e.iter().all(|t| replace_ok_re().is_match(&t.text)))
            .then(|| detail(", which swaps one commit or file for another in every checkout of the repository", "git replace --list works here.")),
        "reflog" => verb_check(
            &e[..e.len().min(1)],
            reflog_safe_re(),
            "the branch the user's own checkout is on, or drop the record of its commits and its stashes",
            "git reflog works here, to read.",
        ),
        _ => return None,
    })
}

lre!(pub(super) helper_name_re, r"^git-(.+)$", "i");
lre!(pub(super) path_prefix_re, r"^(?:\/(?:opt|usr)(?:\/[\w.-]+)?)?\/bin\/|\.exe$", "i");
lre!(pub(super) short_a_re, r"^-(?:$|c*[al]|-a)");
lre!(pub(super) subcommand_name_re, r"^([a-z-]+?)(?:\.exe)*[. ]*$");
lre!(pub(super) wrapper_arg_re, r"^(?:\d+(?:\.\d+)?[smhd]?|[A-Za-z_]\w*=.*)$", "s");
lre!(pub(super) plain_tool_re, r"^(?:cat|chmod|cmp|cp|curl|cut|diff|du|egrep|fgrep|file|grep|head|ln|ls|mkdir|mv|pgrep|pkill|rm|stat|tail|tee|test|touch|type|wc|which)$");
lre!(pub(super) help_re, r"^(?:-h|--help)$");

pub const WRAPPERS: [&str; 11] = ["time", "command", "builtin", "noglob", "env", "nice", "nohup", "sudo", "doas", "stdbuf", "timeout"];
pub const LEADING: [&str; 5] = ["command", "builtin", "time", "noglob", "nocorrect"];
pub const EXEC_LIKE: [&str; 2] = ["exec", "nocorrect"];
pub const EVAL_LIKE: [&str; 17] = ["eval", "source", ".", "exec", "nocorrect", "fc", "coproc", "trap", "enable", "mapfile", "readarray", "hash", "bind", "complete", "compgen", "alias", "let"];
pub const SHELLS: [&str; 19] =
    ["bash", "sh", "zsh", "dash", "ksh", "mksh", "ash", "hush", "rbash", "fish", "csh", "tcsh", "rsh", "busybox", "toybox", "wsl", "su", "runuser", "cmd"];
pub const SHELLS_EXTRA: [&str; 2] = ["powershell", "pwsh"];

pub fn shared_state(e: &[String], t: usize, n: usize, runtime: &dyn Fn(usize) -> bool) -> Option<Detail> {
    let a = helper_name_re().captures(&base_name(at(e, t))).and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    let u: Vec<String> = e.iter().map(|p| path_prefix_re().replace_all(p, "")).collect();
    let via_a = a.is_some() && u.iter().take(t).any(|p| short_a_re().is_match(p));
    let mut candidates: Vec<(String, usize)> = vec![(a.clone().unwrap_or_else(|| e.get(n).cloned().unwrap_or_default()), if a.is_some() { t + 1 } else { n + 1 })];
    if via_a {
        candidates.extend(e.iter().skip(t + 1).enumerate().map(|(y, p)| (p.clone(), t + y + 2)));
    }
    let s: Vec<(String, usize)> = candidates
        .into_iter()
        .map(|(p, y)| (subcommand_name_re().captures(&p.to_lowercase()).and_then(|c| c.get(1).map(|m| m.as_str().to_string())).unwrap_or_default(), y))
        .filter(|(p, _)| catalog(p, &[]).is_some())
        .collect();
    let first = s.first()?;
    let o = u.iter().position(|p| !WRAPPERS.contains(&p.as_str()) && !wrapper_arg_re().is_match(p));
    let h = o.and_then(|o| u.get(o)).map_or("", String::as_str);
    if plain_tool_re().is_match(h) || (o == Some(t) && [at(e, t + 1), at(e, first.1)].iter().any(|p| help_re().is_match(p))) || !master_gate() {
        return None;
    }
    for (p, y) in &s {
        let words: Vec<W> = e.iter().skip(*y).enumerate().map(|(g, d)| W { text: d.clone(), runtime: runtime(y + g) }).collect();
        if let Some(Some(r)) = catalog(p, &words) {
            if o == Some(t) {
                return Some(Detail { detail: format!("runs git {p}{}", r.detail), remedy: r.remedy });
            }
            let d = show(if h.starts_with('-') { at(&u, 0) } else { h });
            return Some(detail(format!("has git {p}{}, behind {d}", r.detail), format!("{} Whether {d} runs it is not known here.", r.remedy)));
        }
    }
    None
}

struct Operands {
    operands: Vec<usize>,
    unknown: Option<usize>,
}

fn scan_operands(e: &[String], value_options: &[&str], short_value: Option<&Re>, unknown: Option<&dyn Fn(&str) -> bool>) -> Operands {
    let mut a: Vec<usize> = Vec::new();
    let mut u = 0;
    while u < e.len() {
        let m = &e[u];
        if m == "--" || (m == "--end-of-options" && gate_dapper()) {
            a.extend(u + 1..e.len());
            break;
        }
        if m == "-" || !m.starts_with('-') {
            a.push(u);
        } else if if m.starts_with("--") { value_options.iter().any(|s| s.starts_with(m.as_str())) } else { short_value.is_some_and(|r| r.is_match(m)) } {
            u += 1;
        } else if a.is_empty() && unknown.is_some_and(|f| !f(m)) {
            return Operands { operands: a, unknown: Some(u) };
        }
        u += 1;
    }
    Operands { operands: a, unknown: None }
}

struct VerbSpec {
    verb: &'static str,
    options: &'static [&'static str],
    value_options: &'static [&'static str],
}

lre!(pub(super) bundle_short_re, r"^-[qh]+$");
lre!(pub(super) worktree_short_re, r"^-[dfqh]*(?:[dfqh]|[bB].+)$", "s");
lre!(pub(super) worktree_short_value_re, r"^-[dfq]*[bB]$", "s");

const BUNDLE: VerbSpec = VerbSpec {
    verb: "create",
    options: &["--quiet", "--progress", "--all-progress", "--all-progress-implied"],
    value_options: &["--version"],
};
const WORKTREE: VerbSpec = VerbSpec {
    verb: "add",
    options: &["--force", "--detach", "--checkout", "--lock", "--orphan", "--track", "--guess-remote", "--relative-paths", "--quiet"],
    value_options: &["--reason"],
};

fn verb_spec(name: &str) -> Option<&'static VerbSpec> {
    match name {
        "bundle" => Some(&BUNDLE),
        "worktree" => Some(&WORKTREE),
        _ => None,
    }
}

struct VerbRead {
    path: Option<usize>,
    unknown: Option<usize>,
}

fn verb_read(name: Option<&str>, t: &[String]) -> Option<VerbRead> {
    let n = verb_spec(name.unwrap_or(""))?;
    let r = t.iter().position(|i| !i.starts_with('-'));
    if r.map(|r| t[r].as_str()) != Some(n.verb) {
        return None;
    }
    let r = r.expect("a verb was found");
    let known: Vec<&str> = ["--help", "--help-all"].into_iter().chain(n.options.iter().copied()).chain(n.value_options.iter().copied()).collect();
    let (short_option, short_value) = if n.verb == "create" { (bundle_short_re(), None) } else { (worktree_short_re(), Some(worktree_short_value_re())) };
    let probe = |i: &str| {
        let o = before(i, "=");
        let o = o.strip_prefix("--no-").map_or(o.clone(), |rest| format!("--{rest}"));
        if i.starts_with("--") { o.len() > 2 && known.iter().any(|h| h.starts_with(&o)) } else { short_option.is_match(i) }
    };
    let rest = &t[r + 1..];
    let Operands { operands, unknown } = scan_operands(rest, n.value_options, short_value, Some(&probe));
    let s = r + 1;
    Some(VerbRead { path: operands.first().map(|u| s + u), unknown: unknown.map(|m| s + m) })
}

struct OutputFlag {
    flag: &'static str,
    subcommands: Option<&'static [&'static str]>,
}

const OUTPUT_FLAGS: [OutputFlag; 8] = [
    OutputFlag { flag: "--output", subcommands: None },
    OutputFlag { flag: "--output-directory", subcommands: Some(&["bugreport", "diagnose", "format-patch"]) },
    OutputFlag { flag: "--export-marks", subcommands: Some(&["fast-export", "fast-import"]) },
    OutputFlag { flag: "--export-pack-edges", subcommands: Some(&["fast-import"]) },
    OutputFlag { flag: "--file", subcommands: Some(&["credential-store"]) },
    OutputFlag { flag: "--pid-file", subcommands: Some(&["daemon"]) },
    OutputFlag { flag: "--prefix", subcommands: Some(&["checkout-index"]) },
    OutputFlag { flag: "--suffix", subcommands: Some(&["bugreport", "diagnose", "format-patch"]) },
];
const SEPARATE_GIT_DIR: OutputFlag = OutputFlag { flag: "--separate-git-dir", subcommands: Some(&["clone"]) };
const O_STYLE: [&str; 6] = ["archive", "bugreport", "diagnose", "format-patch", "index-pack", "mailsplit"];
const POSITIONAL_WRITERS: [&str; 4] = ["index-pack", "mailinfo", "mailsplit", "merge-file"];
const CLONE_VALUE_OPTIONS: [&str; 18] = [
    "--branch", "--bundle-uri", "--config", "--depth", "--filter", "--jobs", "--object-format", "--origin", "--ref-format", "--reference", "--reference-if-able", "--revision",
    "--separate-git-dir", "--server-option", "--shallow-exclude", "--shallow-since", "--template", "--upload-pack",
];

lre!(pub(super) o_short_re, r"^-[A-Za-z0-9]*?o(.*)$", "s");
lre!(pub(super) s_short_re, r"^-s(.*)$", "s");
lre!(pub(super) clone_short_re, r"^-[46lnqsv]*[bcjou]$");
lre!(pub(super) init_path_re, r"^(?:[\\/]|[A-Za-z]:|\.\.)");
lre!(pub(super) dotdot_re, r"(?:^|[\\/])\.\.(?:[\\/]|$)");

pub type Flagged = (String, String);

pub fn write_targets(name: Option<&str>, t: &[String]) -> Vec<Flagged> {
    let mut n: Vec<Flagged> = Vec::new();
    let r = name.map(lower_name);
    let a = t.iter().position(|x| x == "--");
    let u = gate_dapper();
    let table: Vec<&OutputFlag> = OUTPUT_FLAGS.iter().chain(u.then_some(&SEPARATE_GIT_DIR)).collect();
    let s = if u { verb_read(r.as_deref(), t) } else { None };
    for (i, o) in t.iter().enumerate() {
        let h = before(o, "=");
        if h.len() > 2 && h.starts_with("--") {
            let p = table.iter().find(|f| f.flag.starts_with(&h) && (f.subcommands.is_none() || r.is_none() || f.subcommands.is_some_and(|d| d.contains(&r.as_deref().unwrap_or("")))));
            let y = if h == *o { t.get(i + 1).cloned() } else { Some(o[h.len() + 1..].to_string()) };
            if let (Some(p), Some(y)) = (p, y) {
                n.push((p.flag.to_string(), y));
            }
        } else if r.as_deref().is_some_and(|r| O_STYLE.contains(&r)) {
            let p = o_short_re().captures(o).and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
            let y = if p.as_deref() == Some("") { t.get(i + 1).cloned() } else { p };
            if let Some(y) = y {
                n.push(("-o".into(), y));
            }
            let rr = s_short_re().captures(o).and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
            let d = if rr.as_deref() == Some("") { t.get(i + 1).cloned() } else { rr };
            if matches!(r.as_deref(), Some("bugreport" | "diagnose")) {
                if let Some(d) = d {
                    n.push(("--suffix".into(), d));
                }
            }
        }
        let positional = o != "--" && (!o.starts_with('-') || a.is_some_and(|a| i > a));
        if positional {
            if let Some(r) = r.as_deref() {
                if POSITIONAL_WRITERS.contains(&r) || (r == "interpret-trailers" && t.iter().any(|p| p.len() > 2 && "--in-place".starts_with(p.as_str()))) {
                    n.push((r.to_string(), o.clone()));
                }
            }
        }
    }
    match r.as_deref() {
        Some("clone") => {
            let ops = scan_operands(t, &CLONE_VALUE_OPTIONS, Some(clone_short_re()), None).operands;
            for o in ops.iter().skip(1) {
                n.push(("clone".into(), t[*o].clone()));
            }
        }
        Some(r @ ("init" | "init-db")) => {
            for i in t {
                if init_path_re().is_match(i) || (u && dotdot_re().is_match(i)) {
                    n.push((r.to_string(), i.clone()));
                }
            }
        }
        r if s.as_ref().is_some_and(|s| s.path.is_some()) => {
            let s = s.as_ref().expect("checked");
            let i = t[s.path.expect("checked")].clone();
            let r = r.unwrap_or("");
            if r != "bundle" || i != "-" {
                n.push((format!("{r} {}", verb_spec(r).map_or("", |v| v.verb)), i));
            }
        }
        Some("filter-branch") => {
            for (i, o) in t.iter().enumerate() {
                if o == "-d" {
                    if let Some(h) = t.get(i + 1) {
                        n.push(("-d".into(), h.clone()));
                    }
                }
            }
        }
        _ => {}
    }
    n
}

lre!(pub(super) write_verbs_re, r"^(?:archive|bugreport|checkout-index|credential-store|daemon|diagnose|fast-export|fast-import|filter-branch|format-patch|index-pack|mailsplit)(?:\.exe)*$", "i");
lre!(pub(super) verb_word_re, r"^[a-z-]*$");
lre!(pub(super) add_like_re, r"^(?:add|commit|init|init-db|mv|rm|tag)(?:\.exe)*$", "i");
lre!(pub(super) add_re, r"^add(?:\.exe)*$", "i");
lre!(pub(super) edit_flag_re, r"^-[A-Za-z]*e");
lre!(pub(super) range_head_re, r"^\.\.\.?HEAD$");
lre!(pub(super) star_ext_re, r"^\*[\w-]*\.[\w.-]+$");

fn running_options(name: &str) -> &'static [&'static str] {
    match name {
        "archive" => &["--exec"],
        "clone" => &["-c", "-u", "--config", "--template", "--upload-pack"],
        "daemon" => &["--access-hook"],
        "difftool" => &["-x", "--extcmd"],
        "fetch" => &["--upload-pack"],
        "fetch-pack" => &["--exec", "--upload-pack"],
        "filter-branch" => &["--commit-filter", "--env-filter", "--index-filter", "--msg-filter", "--parent-filter", "--setup", "--tag-name-filter", "--tree-filter"],
        "grep" => &["-O", "--open-files-in-pager"],
        "instaweb" => &["-d", "--httpd"],
        "ls-remote" => &["-u", "--exec", "--upload-pack"],
        "pull" => &["--upload-pack"],
        "push" => &["--exec", "--receive-pack"],
        "rebase" => &["-x", "--exec"],
        "send-pack" => &["--exec", "--receive-pack"],
        _ => &[],
    }
}

fn short_flags(name: &str) -> &'static str {
    match name {
        "clone" => "46lnqsv",
        "difftool" => "dgy",
        "grep" => "0-9EFGHILPRWachilnopqrvwxyz",
        "instaweb" => "l",
        "ls-remote" => "bhqrt",
        "rebase" => "fikmnpqrv",
        _ => "",
    }
}

const REMOTE_VERBS: [&str; 12] = ["archive", "clone", "fetch", "fetch-pack", "ls-remote", "pull", "push", "remote", "request-pull", "send-pack", "submodule", "subtree"];
const PLAIN_VERBS: [&str; 7] = ["commit", "grep", "log", "notes", "show", "stash", "tag"];

pub fn runtime_word(e: &[String], globs: Option<&[bool]>, has_glob: bool, r: usize) -> bool {
    let a = at(e, r);
    let u = globs.map_or(has_glob, |g| g.get(r) == Some(&true));
    has_placeholder(a) || (u && glob_index(a).is_some())
}

pub fn runtime_or_tilde(e: &[String], globs: Option<&[bool]>, has_glob: bool, r: usize) -> bool {
    lre!(pub(super) tilde_re, r"^~|\{\}");
    runtime_word(e, globs, has_glob, r) || tilde_re().is_match(at(e, r))
}

pub fn unverified_word(e: &str, t: &[String], n: Option<&[bool]>, r: bool, a: usize, u: usize) -> Option<String> {
    if !gate_a() {
        return None;
    }
    let m = lower_name(e);
    let s = verb_spec(&m).is_some() && gate_dapper();
    let i = if s { verb_read(Some(&m), &t[u.min(t.len())..]) } else { None };
    if let Some(unknown) = i.as_ref().and_then(|i| i.unknown) {
        return t.get(u + unknown).cloned();
    }
    let tail = &t[u.min(t.len())..];
    let o = tail.iter().find(|d| !d.starts_with('-')).map_or("", String::as_str);
    let h = write_verbs_re().is_match(e) || (s && (i.is_some() || !verb_word_re().is_match(o)));
    let p = match i.as_ref().and_then(|i| i.path) {
        None => t.len(),
        Some(path) => u + path,
    };
    let y = !running_options(&m).is_empty() || REMOTE_VERBS.contains(&m.as_str());
    let globs_over_tail = || count(&(0..t.len()).collect::<Vec<_>>(), |&d| d >= u && glob_index(&t[d]).is_some() && n.map_or(r, |n| n.get(d) == Some(&true)));
    let rr = !add_like_re().is_match(e)
        || (add_re().is_match(e)
            && (tail.iter().any(|d| edit_flag_re().is_match(d) || (d.len() > 2 && "--edit".starts_with(d.as_str())))
                || (tail.iter().any(|d| has_placeholder(d)) && globs_over_tail() + count(tail, |d| has_placeholder(d)) > 1)));
    for d in u..t.len() {
        let g = &t[d];
        let l = glob_index(g);
        if m == "config" && runtime_word(t, n, r, d) {
            return Some(g.clone());
        }
        if REMOTE_VERBS.contains(&m.as_str()) && runtime_word(t, n, r, d) {
            let s = l.is_some() && n.map_or(r, |n| n.get(d) == Some(&true));
            let tt = before_placeholder(if s { &g[..l.expect("glob")] } else { g });
            let b = tt[tt.rfind('=').map_or(0, |i| i + 1)..].to_lowercase();
            let c = b.trim();
            if (!b.is_empty() && c.is_empty()) || (!c.is_empty() && ("ext::".starts_with(c) || "fd::".starts_with(c))) {
                return Some(g.clone());
            }
        }
        let f = i.as_ref().and_then(|i| i.path).is_some() && d != p && !g.starts_with('-') && after_leading_placeholder(g).is_none();
        if h && ((has_placeholder(g) && !f) || g.starts_with('~') || g.contains("{}")) {
            return Some(g.clone());
        }
        let k = if rr { after_leading_placeholder(g) } else { None };
        if let Some(k) = k {
            if !range_head_re().is_match(k) || y {
                return Some(g.clone());
            }
        }
        if let Some(l) = l {
            if runtime_word(t, n, r, d)
                && (h
                    || (l == 0 && g.contains('/'))
                    || (rr && ((g.starts_with('-') && !g[..l].contains('=')) || (l == 0 && (y || !star_ext_re().is_match(g)))))
                    || (l > (if a == 0 || rr { 0 } else { 2 }) && OUTPUT_FLAGS.iter().any(|f| f.flag.starts_with(&g[..l]))))
            {
                return Some(g.clone());
            }
        }
    }
    let _ = (&PLAIN_VERBS, short_flags);
    None
}

lre!(pub(super) safe_config_re, r"^(?:(?:advice|alias|author|color|column|committer|i18n|log|status|user)\.[^\n]*|commit\.(?:gpgsign|template)|core\.(?:abbrev|autocrlf|commentchar|excludesfile|filemode|ignorecase|longpaths|precomposeunicode|quotepath|safecrlf|sharedrepository|symlinks|untrackedcache|whitespace)|fetch\.(?:parallel|prune|prunetags)|gc\.(?:auto|autodetach)|help\.autocorrect|diff\.(?:algorithm|colormoved|context|mnemonicprefix|noprefix|renamelimit|renames)|http\.(?:lowspeedlimit|lowspeedtime|postbuffer|version)|init\.(?:defaultbranch|templatedir)|maintenance\.auto|merge\.(?:conflictstyle|ff|renamelimit|renames)|pack\.threads|protocol\.version|pull\.(?:ff|rebase)|push\.(?:autosetupremote|default)|rebase\.(?:autosquash|autostash|updaterefs)|safe\.directory|submodule\.recurse|tag\.gpgsign)$");
lre!(pub(super) program_config_re, r"^(?:core\.(?:editor|fsmonitor|pager)|credential\.helper|pager\.[^\n]+|sequence\.editor)$");
lre!(pub(super) shared_config_re, r"^(?:alias\.[^\n]*|core\.sharedrepository|help\.autocorrect|init\.templatedir|commit\.(?:gpgsign|template)|core\.excludesfile|safe\.directory|tag\.gpgsign|user\.signingkey)$");
lre!(pub(super) harmless_value_re, r"^(?:|:|cat|false|true)$");
lre!(pub(super) protocol_re, r"^(?:protocol\.(?:\w+\.)?allow|core\.(?:sshcommand|gitproxy))$");

pub fn forbidden_config(e: &str) -> bool {
    e == "core.worktree"
        || e == "core.bare"
        || e == "format.outputdirectory"
        || e == "format.suffix"
        || e.starts_with("include.")
        || e.starts_with("includeif.")
        || (gate_init() && (e == "init.templatedir" || e == "core.sharedrepository" || e == "help.autocorrect" || e.starts_with("alias.")))
        || protocol_re().is_match(e)
}

const CONFIG_VALUE_OPTIONS: [&str; 7] = ["--blob", "--comment", "--default", "--file", "--type", "--url", "--value"];
const CONFIG_READ: [&str; 7] = ["--get", "--get-all", "--get-color", "--get-colorbool", "--get-regexp", "--get-urlmatch", "--list"];
const CONFIG_WRITE: [&str; 4] = ["--add", "--replace-all", "--unset", "--unset-all"];
const CONFIG_EDIT: [&str; 3] = ["--edit", "--remove-section", "--rename-section"];

lre!(pub(super) z_f_re, r"^-z*f");
lre!(pub(super) z_f_end_re, r"^-z+f$");
lre!(pub(super) z_l_re, r"^-z*l");
lre!(pub(super) z_e_re, r"^-z*e");

pub fn opt_out(e: &str, t: &[String]) -> Option<Detail> {
    let n = lower_name(e);
    let runs = running_options(&n);
    let flagged = if gate_a() {
        t.iter().find(|i| {
            let o = before(i, "=");
            n == "remote-ext"
                || n == "for-each-repo"
                || (!PLAIN_VERBS.contains(&n.as_str()) && ext_fd_re().is_match(i))
                || runs.iter().any(|h| {
                    if h.len() > 2 {
                        o.len() > 2 && h.starts_with(&o)
                    } else {
                        let pattern = format!("^-[{}]*{}", short_flags(&n), &h[1..]);
                        re(&pattern, "").is_match(i)
                    }
                })
        })
    } else {
        None
    };
    if n == "config" && gate_a() {
        let (mut i, mut o, mut h, mut p, mut y) = (0usize, false, false, false, false);
        while i < t.len() {
            let f = &t[i];
            if f == "--" {
                i += 1;
                break;
            }
            if !f.starts_with('-') {
                break;
            }
            let k = before(f, "=");
            let s = |x: &str| k.len() > 2 && x.starts_with(k.as_str());
            y = y || z_f_re().is_match(f) || s("--file");
            if f == "-f" || z_f_end_re().is_match(f) {
                i += 1;
            } else if CONFIG_VALUE_OPTIONS.iter().any(|x| s(x)) {
                i += if f.contains('=') { 0 } else { 1 };
            }
            o = o || CONFIG_READ.iter().any(|x| s(x)) || z_l_re().is_match(f);
            h = h || CONFIG_WRITE.iter().any(|x| s(x));
            p = p || CONFIG_EDIT.iter().any(|x| s(x)) || z_e_re().is_match(f);
            i += 1;
        }
        let r = &t[i.min(t.len())..];
        let d = r.first().map(String::as_str);
        p = p || matches!(d, Some("edit" | "remove-section" | "rename-section")) || r.iter().any(|f| CONFIG_EDIT.iter().any(|k| f.len() > 2 && k.starts_with(f.as_str())));
        let l: Option<String> = if o || matches!(d, Some("get" | "list")) {
            None
        } else if matches!(d, Some("set" | "unset")) {
            r.get(1).cloned()
        } else if h || r.len() > 1 || has_placeholder(d.unwrap_or("")) {
            d.map(str::to_string)
        } else {
            None
        };
        if p {
            return Some(detail("rewrites the configuration the shared checkout reads", "Ask the person to change it."));
        }
        if let Some(l) = l {
            let lower = l.to_lowercase();
            if y || !safe_config_re().is_match(&lower) || forbidden_config(&lower) || shared_config_re().is_match(&lower) {
                return Some(detail(
                    format!("sets {l} in the configuration the shared checkout reads"),
                    "Pass it for one command with `git -c` if it's a setting that allows, or ask the person to set it.",
                ));
            }
        }
    }
    if let Some(a) = flagged {
        return Some(detail(format!("passes {a} to git, which runs a program that can't be verified"), "Run it without that option or remote."));
    }
    if n == "merge-index" && !t.is_empty() && gate_a() {
        return Some(detail("runs git merge-index, which can start a program that can't be verified", "Merge the file with git merge-file or git merge instead."));
    }
    if n == "bisect" && gate_bisect() {
        let (i, o) = (t.first(), t.get(1));
        if let Some(i) = i {
            if glob_index(i).is_some() || has_placeholder(i) {
                return Some(detail(
                    format!("has a word after git bisect ({}) that the shell may expand, so this check can't tell which bisect verb it is", show(i)),
                    "Spell the bisect verb out, with no glob or command output.",
                ));
            }
            if i == "run" || ((i == "view" || i == "visualize") && o.is_some_and(|o| !o.starts_with('-'))) {
                return Some(detail(
                    format!("asks git bisect {i} to start another program, which can't be verified"),
                    if i == "run" { "Run the test yourself, then mark each commit with git bisect good or git bisect bad.".to_string() } else { format!("Give git bisect {i} only git log options, such as --oneline.") },
                ));
            }
        }
    }
    if n == "maintenance" && gate_maintenance() {
        if let Some(i) = maintenance("git maintenance", t) {
            return Some(i);
        }
    }
    if internal_helper(&n) {
        return Some(detail(
            format!("names {n}, which looks like one of git's internal helpers (a git command with -- in its name), some of which write outside the worktree"),
            "Run the ordinary git command instead, add the missing space if -- starts an option, or write a path as ./name.",
        ));
    }
    let u = t.iter().position(|x| x == "--");
    let m = &t[..u.unwrap_or(t.len())];
    let s = |i: &str, o: Option<&str>| m.iter().any(|h| (h.len() > 2 && i.starts_with(h.as_str())) || o.is_some_and(|o| re(o, "").is_match(h)));
    if (n == "checkout" || n == "switch") && s("--ignore-other-worktrees", None) {
        return Some(detail(
            "passes --ignore-other-worktrees, which lets git take a branch that another worktree has checked out",
            format!("Use a branch of its own: git {n} {} <new-branch> <commit>.", if n == "switch" { "-c" } else { "-b" }),
        ));
    }
    if n == "worktree" && m.first().is_some_and(|x| x == "add") && s("--force", Some(r"^-[dq]*f")) {
        return Some(detail(
            "passes --force to git worktree add, which lets git check out a branch that another worktree has checked out",
            "Run it without that option, adding -b <new-branch> to make a new branch. If git says the path is registered but missing, run git worktree prune first.",
        ));
    }
    if n == "fetch" && s("--update-head-ok", Some(r"^-[46afkmnpPqtv]*u")) {
        return Some(detail("passes --update-head-ok to git fetch, which lets git move a branch that another worktree has checked out", "Fetch into a branch of its own, without that option."));
    }
    if n == "fast-import" && s("--allow-unsafe-features", None) {
        return Some(detail("passes --allow-unsafe-features to git fast-import, which lets the input stream name paths to write", "Run git fast-import without that option."));
    }
    if n == "apply" && s("--unsafe-paths", None) {
        return Some(detail(
            "passes --unsafe-paths to git apply, which lets a patch write outside the worktree, into the shared checkout or its .git",
            "Run git apply without that option, with a patch whose paths stay inside the worktree.",
        ));
    }
    None
}

lre!(pub(super) ext_fd_re, r"(?:^|=)(?:ext|fd)::", "i");
lre!(pub(super) register_start_re, r"^(?:register|start)$", "i");
lre!(pub(super) scalar_verb_re, r"^(?:register|clone|reconfigure)$", "i");
lre!(pub(super) run_re, r"^run$", "i");
lre!(pub(super) all_config_re, r"^(?:all|config)$", "i");
lre!(pub(super) start_re, r"^start$", "i");

pub fn maintenance(e: &str, t: &[String]) -> Option<Detail> {
    let mut n = 0;
    while e == "git maintenance" && (at(t, n) == "--" || at(t, n) == "--end-of-options") {
        n += 1;
    }
    let r = t.get(n)?;
    if r.starts_with('-') {
        return None;
    }
    let a = if e == "scalar" { "" } else { " If git is only text here, put the whole phrase inside one pair of quotes." };
    let u = if e == "scalar" { "git gc and git maintenance run still work here" } else { "git gc and git maintenance run, stop, unregister and is-needed still work here" };
    let m = e == "scalar" && run_re().is_match(r);
    let s = if m { t.iter().enumerate().position(|(p, h)| p > n && !h.starts_with('-')) } else { None };
    let i: Option<&String> = if m { s.map(|s| &t[s]) } else { Some(r) };
    if let Some(i) = i {
        lre!(pub(super) braces_re, r"[{}]");
        if braces_re().is_match(i) || has_placeholder(i) || (!i.contains('/') && (glob_index(i).is_some() || i.starts_with('~'))) {
            return Some(detail(
                format!(
                    "has a word after {} ({}) that is filled in only when the command runs, so this check can't tell whether it registers the repository for background git maintenance, which would write your global git configuration",
                    if m { "scalar run" } else { e },
                    show(i)
                ),
                format!("Spell that word out, or write a file pattern as a path (./*.ts); {u}.{a}"),
            ));
        }
    }
    if m {
        return i.filter(|i| all_config_re().is_match(i)).map(|i| {
            detail(
                format!("is scalar run {}, which registers the repository in your global git configuration and starts background git maintenance on it, a job that keeps running after this session", i.to_lowercase()),
                format!("Run the single task instead (scalar run fetch, commit-graph, loose-objects or pack-files); {u}.{a}"),
            )
        });
    }
    if !(if e == "scalar" { scalar_verb_re() } else { register_start_re() }).is_match(r) {
        return None;
    }
    let d = if e == "scalar" {
        format!("is scalar {}, which registers the repository in your global git configuration and starts background git maintenance on it, a job that keeps running after this session", r.to_lowercase())
    } else if start_re().is_match(r) {
        "is git maintenance start, which adds the repository to your global git configuration and installs a scheduled job that keeps running git on it after this session".to_string()
    } else {
        format!(
            "is git maintenance register, which adds the repository to your global git configuration{}, where any scheduled git maintenance keeps running git on it after this session",
            if t.iter().any(|h| h.starts_with("--config-file")) { " (or to the file --config-file names)" } else { "" }
        )
    };
    Some(detail(d, format!("Leave background maintenance for the person to set up outside this session; {u}.{a}")))
}

lre!(pub(super) scalar_path_re, r"(?:^|[\\/])scalar(?:\.exe)?$", "i");
lre!(pub(super) dash_a_re, r"^-[cl]*a$");

pub fn scalar(e: &[String]) -> Option<Detail> {
    if !gate_maintenance() {
        return None;
    }
    let mut t = 0;
    while t < e.len() && (LEADING.contains(&e[t].to_lowercase().as_str()) || EXEC_LIKE.contains(&e[t].to_lowercase().as_str())) {
        let n = e[t].to_lowercase();
        t += 1;
        while t < e.len() && e[t].starts_with('-') {
            t += if n == "exec" && dash_a_re().is_match(&e[t]) { 2 } else { 1 };
        }
    }
    if !scalar_path_re().is_match(at(e, t)) {
        return None;
    }
    t += 1;
    while matches!(at(e, t), "-C" | "-c") {
        t += 2;
    }
    maintenance("scalar", &e[t.min(e.len())..])
}

#[derive(Debug)]
pub enum Globals {
    Runtime(String),
    WriteGlob(String),
    OptOut(Detail),
    InitWord { word: String, option: Option<String>, behind: Option<String> },
    Opaque(String),
    Read(Read),
}

#[derive(Debug, Default)]
pub struct Read {
    pub chdirs: Vec<String>,
    pub pins: Vec<(String, String)>,
    pub bare: bool,
    pub writes: Vec<Flagged>,
    pub at: usize,
    pub word_globs: Option<Vec<bool>>,
}

const INIT_OPTIONS: [&str; 3] = ["--template", "--separate-git-dir", "--shared"];
const VALUE_GLOBALS: [&str; 4] = ["--namespace", "--attr-source", "--shallow-file", "--super-prefix"];
const PINS: [&str; 2] = ["--git-dir", "--work-tree"];

fn init_option(e: &str) -> Option<&'static str> {
    let t = before(e, "=");
    if t.len() > 2 && t.starts_with("--") { INIT_OPTIONS.iter().copied().find(|n| n.starts_with(&t)) } else { None }
}

fn init_words(e: &[String], t: Option<&[bool]>, n: bool, r: usize) -> Option<(String, Option<String>)> {
    for a in r..e.len() {
        let u = &e[a];
        let m = init_option(u);
        if m.is_some() || runtime_or_tilde(e, t, n, a) {
            return Some((u.clone(), m.map(str::to_string)));
        }
    }
    None
}

lre!(pub(super) git_dash_re, r"^git-(.+)$", "i");
lre!(pub(super) git_init_bin_re, r"^git-init(?:-db)?(?:\.exe)*$", "i");
lre!(pub(super) init_word_re, r"^init(?:-db)?(?:\.exe)*$", "i");
lre!(pub(super) tilde_plus_re, r"^~[+\d-]");
lre!(pub(super) allow_unsafe_re, r"^--(?:allow-u|unsafe)");
lre!(pub(super) arg0_re, r"^(?:-[a-z]*a|--a(?:r(?:g(?:v0?)?)?)?=)git-(?!init)", "i");
lre!(pub(super) arg0_flag_re, r"^(?:-[a-z]*a|--a(?:r(?:g(?:v0?)?)?)?)$", "i");
lre!(pub(super) git_not_init_re, r"^git-(?!init)", "i");
lre!(pub(super) hooks_path_c_re, r"^(?:core\.hookspath)$");
lre!(pub(super) include_re, r"^git-");

pub fn globals(e: &[String], t: usize, n: bool, r: Option<&[bool]>, hooks_path_null: bool) -> Globals {
    let mut chdirs: Vec<String> = Vec::new();
    let mut pins: Vec<(String, String)> = Vec::new();
    let mut bare = false;
    let mut writes: Vec<Flagged> = Vec::new();
    let mut o = t + 1;
    let h = gate_runtime_words();
    let p = r.filter(|r| r.len() == e.len());
    let y = gate_init();
    let helper = git_dash_re().captures(&base_name(at(e, t))).and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
    if let Some(r_) = &helper {
        if r_.contains('~') && gate_a() {
            return Globals::WriteGlob(at(e, t).to_string());
        }
        writes.extend(write_targets(Some(r_), &e[t + 1..]));
    }
    if y && git_init_bin_re().is_match(&base_name(at(e, t))) {
        if let Some((word, option)) = init_words(e, p, n, t + 1) {
            return Globals::InitWord { word, option, behind: None };
        }
    }
    if let Some(r_) = &helper {
        if let Some(l) = opt_out(r_, &e[t + 1..]) {
            return Globals::OptOut(l);
        }
        if let Some(f) = unverified_word(r_, e, p, n, t, t + 1) {
            return Globals::WriteGlob(f);
        }
    }
    while o < e.len() {
        let l = &e[o];
        if l == "--" {
            break;
        }
        if l.starts_with("--exec-path=") && gate_a() {
            return Globals::Opaque(before(l, "="));
        }
        if l == "-C" {
            let Some(next) = e.get(o + 1) else { break };
            chdirs.push(next.clone());
            o += 2;
            continue;
        }
        if l == "--bare" {
            bare = true;
            o += 1;
            continue;
        }
        if let Some(f) = PINS.iter().find(|f| l == *f || l.starts_with(&format!("{f}="))) {
            let value = if l == f { e.get(o + 1).cloned() } else { Some(l[f.len() + 1..].to_string()) };
            let Some(value) = value else { break };
            pins.push((f.to_string(), value));
            o += if l == f { 2 } else { 1 };
            continue;
        }
        if l == "-c" || l == "--config-env" || l.starts_with("--config-env=") {
            let eq_form = l.starts_with("--config-env=");
            let b = if eq_form { l[13..].to_string() } else { e.get(o + 1).cloned().unwrap_or_default() };
            if has_placeholder(&b) {
                return Globals::Opaque(format!("{} <runtime-computed>", before(l, "=")));
            }
            let idx = if eq_form { o } else { o + 1 };
            if h && runtime_word(e, p, n, idx) {
                return Globals::Runtime(b);
            }
            if y && (before(&b, "=").contains("{}") || b.starts_with('~')) {
                return Globals::Runtime(b);
            }
            let c = if l.starts_with("--config-env") {
                let cut = b.rfind('=').unwrap_or(0);
                let head = &b[..cut];
                if head.is_empty() { b.clone() } else { head.to_string() }
            } else {
                before(&b, "=")
            }
            .to_lowercase();
            let hooks = !l.starts_with("--config-env") && ((program_config_re().is_match(&c) && harmless_value_re().is_match(b.get(c.len() + 1..).unwrap_or(""))) || (c == "core.hookspath" && hooks_path_null));
            if forbidden_config(&c) || (gate_a() && c.contains('.') && !runtime_word(e, p, n, idx) && !safe_config_re().is_match(&c) && !hooks) {
                return Globals::Opaque(format!("{} {}", before(l, "="), c));
            }
            o += if eq_form { 1 } else { 2 };
            continue;
        }
        if VALUE_GLOBALS.contains(&l.as_str()) {
            if h && runtime_word(e, p, n, o + 1) {
                return Globals::Runtime(at(e, o + 1).to_string());
            }
            if y && at(e, o + 1).contains("{}") {
                return Globals::Runtime(at(e, o + 1).to_string());
            }
            o += 2;
            continue;
        }
        if h && runtime_word(e, p, n, o) {
            return Globals::Runtime(l.clone());
        }
        if y && (l.contains("{}") || (if t == 0 { l.starts_with('~') } else { tilde_plus_re().is_match(l) })) {
            return Globals::Runtime(l.clone());
        }
        if l.starts_with('-') {
            o += 1;
            continue;
        }
        if y && init_word_re().is_match(l) {
            if let Some((word, option)) = init_words(e, p, n, o + 1) {
                return Globals::InitWord { word, option, behind: None };
            }
        }
        if let Some(k) = opt_out(l, &e[o + 1..]) {
            return Globals::OptOut(k);
        }
        writes.extend(write_targets(Some(l), &e[o + 1..]));
        if let Some(s) = unverified_word(l, e, p, n, t, o + 1) {
            return Globals::WriteGlob(s);
        }
        break;
    }
    if t > 0 {
        let l = &e[t + 1..];
        writes.extend(write_targets(None, l));
        let f: Vec<String> = l.iter().filter(|s| allow_unsafe_re().is_match(s)).cloned().collect();
        if let Some(k) = opt_out("apply", &f).or_else(|| opt_out("fast-import", &f)) {
            return Globals::OptOut(k);
        }
    }
    let d = e[..t].iter().find(|l| arg0_re().is_match(l));
    if let Some(d) = d {
        let start = d.to_lowercase().find("git-").map_or(0, |i| i + 4);
        if gate_a() || internal_helper(&d[start.min(d.len())..]) {
            return Globals::WriteGlob(d.clone());
        }
    }
    if t > 0 && gate_a() && arg0_flag_re().is_match(&e[t - 1]) && git_not_init_re().is_match(&e[t]) {
        return Globals::WriteGlob(e[t].clone());
    }
    if y && t > 0 {
        for l in &e[t + 1..] {
            if let Some(f) = init_option(l) {
                return Globals::InitWord { word: l.clone(), option: Some(f.to_string()), behind: Some(e[0].clone()) };
            }
        }
    }
    let g = e[..t].iter().enumerate().find(|(f, _)| e[0] == "exec" && runtime_word(e, p, n, *f));
    if let (Some((_, g)), true) = (g, gate_a()) {
        return Globals::WriteGlob(g.clone());
    }
    let _ = include_re;
    let _ = hooks_path_c_re;
    Globals::Read(Read { chdirs, pins, bare, writes, at: o, word_globs: p.map(<[bool]>::to_vec) })
}

lre!(pub(super) prefix_env_re, r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$", "s");

pub fn git_index(argv: &[String]) -> Option<usize> {
    argv.iter().position(|t| git_name_re().is_match(&base_name(t)))
}

pub fn git_indices(argv: &[String]) -> Vec<usize> {
    argv.iter().enumerate().filter(|(_, t)| git_name_re().is_match(&base_name(t))).map(|(i, _)| i).collect()
}

fn cd_index(e: &[String]) -> Option<usize> {
    let mut t = 0;
    while t < e.len() && LEADING.contains(&e[t].to_lowercase().as_str()) {
        t += 1;
        while t < e.len() && e[t].starts_with('-') {
            t += 1;
        }
    }
    matches!(at(e, t).to_lowercase().as_str(), "cd" | "pushd" | "popd" | "chdir").then_some(t)
}

pub fn is_cd(e: &[String]) -> bool {
    cd_index(e).is_some()
}

lre!(pub(super) stack_arg_re, r"^[+-]\d+$");

pub fn cd_target(e: &[String], home: &str) -> Option<String> {
    let t = cd_index(e)?;
    let n = e[t].to_lowercase();
    if n == "popd" {
        return None;
    }
    if n == "pushd" && e.len() - t - 1 == 0 {
        return None;
    }
    if e[t + 1..].iter().any(|h| stack_arg_re().is_match(h)) {
        return None;
    }
    let a = &e[t + 1..];
    let u = a.iter().position(|x| x == "--");
    let m: &[String] = &a[..u.unwrap_or(a.len())];
    let s: &[String] = u.map_or(&[], |u| &a[u + 1..]);
    let i = u.is_some() || m.iter().any(|h| h != "-" && h.starts_with('-'));
    let o: Vec<&String> = m.iter().filter(|h| *h == "-" || !h.starts_with('-')).chain(s.iter()).collect();
    if o.is_empty() {
        return if i { None } else { Some(home.to_string()) };
    }
    if o.len() > 1 || o[0] == "-" {
        return None;
    }
    Some(o[0].clone())
}

fn eval_like(word: &str) -> bool {
    EVAL_LIKE.contains(&word) && !EXEC_LIKE.contains(&word)
}

pub fn eval_before_git(e: &[String]) -> Option<String> {
    let t = git_index(e) == Some(0) || is_cd(e);
    e.iter().enumerate().find(|(r, n)| if *r == 0 { eval_like(&base_name(n).to_lowercase()) } else { !t && *n != "." && eval_like(&n.to_lowercase()) }).map(|(_, n)| n.clone())
}

lre!(pub(super) xargs_re, r"^(?:xargs|parallel)$");

pub fn feeds_git(e: &[String]) -> Option<String> {
    if e.is_empty() {
        return None;
    }
    let t = e.iter().any(|a| git_name_re().is_match(&base_name(a)));
    let n = |a: &str| e.iter().any(|u| base_name(u).to_lowercase() == a);
    let r = eval_before_git(e);
    if t && e.iter().any(|a| matches!(base_name(a).to_lowercase().as_str(), "xargs" | "parallel")) {
        return Some("feeds git its arguments from stdin at runtime (xargs/parallel), so the repository it targets cannot be verified".into());
    }
    if t && n("find") && e.iter().any(|a| a == "-execdir" || a == "-okdir") {
        return Some("changes directory per match (find -execdir/-okdir) before running git, so its repository cannot be verified".into());
    }
    if let Some(r) = r {
        if e.len() > 1 {
            return Some(format!("runs a string through {}, which can't be verified to stay inside the worktree", base_name(&r)));
        }
    }
    let _ = xargs_re;
    None
}

#[derive(Clone, Debug)]
pub struct Assign {
    pub name: String,
    pub value: String,
    pub from_operand: bool,
}

#[derive(Debug)]
pub struct Quiet {
    pub name: String,
    pub from_operand: bool,
}

#[derive(Debug)]
pub enum Env {
    Opaque(String),
    Read(EnvRead),
}

#[derive(Debug, Default)]
pub struct EnvRead {
    pub assignments: Vec<Assign>,
    pub env_chdirs: Vec<String>,
    pub env_unmodeled: Option<String>,
    pub program_names: Vec<String>,
    pub quiet_names: Vec<Quiet>,
}

lre!(pub(super) env_flag_re, r"^-[a-zA-Z]");
lre!(pub(super) editor_re, r"^(?:EDITOR|LESSCLOSE|LESSOPEN|MANPAGER|PAGER|SSH_ASKPASS|VISUAL)$");
lre!(pub(super) trace_value_re, r"^(?:\d*|true|false|yes|no|on|off)$", "i");
lre!(pub(super) git_program_env_re, r"^GIT_(?:ASKPASS|DIFFTOOL_EXTCMD|EDITOR|EXEC_PATH|EXTERNAL_DIFF|PAGER|PROXY_COMMAND|SEQUENCE_EDITOR|SSH|SSH_COMMAND)$");
lre!(pub(super) safe_path_re, r"^\/(?:usr\/(?:local\/)?)?s?bin(?::\/(?:usr\/(?:local\/)?)?s?bin)*$");

const PINNED_VARS: [&str; 6] = ["GIT_DIR", "GIT_WORK_TREE", "GIT_COMMON_DIR", "GIT_OBJECT_DIRECTORY", "GIT_INDEX_FILE", "GIT_SHALLOW_FILE"];

pub fn is_pinned_var(upper: &str) -> bool {
    PINNED_VARS.contains(&upper)
}

pub fn is_trace_var(e: &str) -> bool {
    (e.starts_with("GIT_TRACE") || e == "GIT_REDIRECT_STDOUT" || e == "GIT_REDIRECT_STDERR") && gate_a()
}

fn is_program_var(e: &str) -> bool {
    git_program_env_re().is_match(e) && gate_a()
}

pub fn editor_var(e: &str) -> bool {
    editor_re().is_match(e)
}

pub fn editor_assign(e: &str, t: bool) -> bool {
    t && gate_a() && editor_re().is_match(&e.to_uppercase())
}

pub fn untrusted_program_value(e: &str, t: &str) -> bool {
    (e == "PATH" && !safe_path_re().is_match(t)) || (editor_re().is_match(e) && !harmless_value_re().is_match(t))
}

pub fn is_git_env(e: &str) -> bool {
    let t = e.to_uppercase();
    is_pinned_var(&t)
        || is_trace_var(&t)
        || is_program_var(&t)
        || t.starts_with("GIT_CONFIG")
        || t == "GIT_ALLOW_PROTOCOL"
        || ((t == "GIT_TEMPLATE_DIR" || t == "ARGV0") && gate_init())
        || t == "HOME"
        || t == "CDPATH"
        || t == "XDG_CONFIG_HOME"
}

const ASSIGNING: [&str; 7] = ["export", "declare", "typeset", "local", "readonly", "env", "make"];

pub fn env_words(argv: &[String], env_vars: &[(String, String)]) -> Env {
    let t = git_index(argv);
    let n = ASSIGNING.contains(&base_name(at(argv, 0)).to_lowercase().as_str());
    let r = t.unwrap_or(if n { argv.len() } else { 0 });
    let mut a: Vec<Assign> = env_vars.iter().map(|(name, value)| Assign { name: name.clone(), value: value.clone(), from_operand: false }).collect();
    let mut u: Vec<String> = Vec::new();
    let m: &[String] = if argv.is_empty() { &[] } else { &argv[1..r.max(1).min(argv.len())] };
    let mut s = base_name(at(argv, 0)).to_lowercase() == "env";
    let mut i: Option<String> = None;
    let mut o: isize = -1;
    for (d, g) in m.iter().enumerate() {
        if base_name(g).to_lowercase() == "env" {
            s = true;
            continue;
        }
        if let Some(c) = prefix_env_re().captures(g) {
            a.push(Assign { name: c.get(1).map_or("", |x| x.as_str()).to_string(), value: c.get(2).map_or("", |x| x.as_str()).to_string(), from_operand: true });
            continue;
        }
        if s && d as isize != o && !g.starts_with('-') {
            s = false;
        }
        if !s {
            continue;
        }
        if g == "--chdir" {
            if let Some(f) = m.get(d + 1) {
                u.push(f.clone());
                o = d as isize + 1;
            }
        } else if let Some(rest) = g.strip_prefix("--chdir=") {
            u.push(rest.to_string());
        } else if g == "--ignore-environment" {
            continue;
        } else if env_flag_re().is_match(g) {
            let f = &g[1..];
            let mut k = false;
            for (idx, ch) in f.chars().enumerate() {
                if ch == 'i' || ch == 'v' {
                    continue;
                }
                if ch == 'C' || ch == 'u' {
                    let b = &f[idx + 1..];
                    let c = if !b.is_empty() { Some(b.to_string()) } else { m.get(d + 1).cloned() };
                    if b.is_empty() {
                        o = d as isize + 1;
                    }
                    if ch == 'C' {
                        if let Some(c) = c {
                            u.push(c);
                        }
                    }
                    break;
                }
                k = true;
                break;
            }
            if k {
                i.get_or_insert_with(|| g.clone());
            }
        } else if g.starts_with('-') {
            i.get_or_insert_with(|| g.clone());
        }
    }
    let mut seen = std::collections::HashSet::new();
    for x in &a {
        let g = x.name.to_uppercase();
        if is_pinned_var(&g) || is_trace_var(&g) {
            if seen.contains(&g) {
                return Env::Opaque(format!("{} (assigned more than once)", x.name));
            }
            seen.insert(g);
        }
    }
    let mut assignments = Vec::new();
    let mut quiet_names = Vec::new();
    let mut program_names = Vec::new();
    for Assign { name: d, value: g, from_operand: l } in &a {
        let f = d.to_uppercase();
        if f.starts_with("GIT_CONFIG")
            || f == "GIT_ALLOW_PROTOCOL"
            || ((f == "GIT_TEMPLATE_DIR" || f == "ARGV0") && gate_init())
            || (f == "ARGV0" && internal_helper(&re(r"^git-", "i").replace_all(&base_name(g), "")))
            || f == "CDPATH"
            || f == "HOME"
            || f == "XDG_CONFIG_HOME"
            || (is_program_var(&f) && (f == "GIT_EXEC_PATH" || !harmless_value_re().is_match(g)))
            || (t.is_some() && gate_a() && untrusted_program_value(&f, g))
        {
            return Env::Opaque(d.clone());
        }
        if gate_a() && untrusted_program_value(&f, g) {
            program_names.push(d.clone());
        }
        if is_pinned_var(&f) || (is_trace_var(&f) && !trace_value_re().is_match(g)) {
            assignments.push(Assign { name: d.clone(), value: g.clone(), from_operand: *l });
        } else if is_program_var(&f) || is_trace_var(&f) || editor_var(&f) {
            quiet_names.push(Quiet { name: d.clone(), from_operand: *l });
        }
    }
    Env::Read(EnvRead { assignments, env_chdirs: u, env_unmodeled: i, program_names, quiet_names })
}

pub fn is_declaring(argv: &[String]) -> bool {
    ["export", "declare", "typeset", "local", "readonly"].contains(&at(argv, 0))
}

lre!(pub(super) declare_name_re, r"^([A-Za-z_][A-Za-z0-9_]*)(?:\+?=|$)");
lre!(pub(super) plus_minus_re, r"^[-+]");
lre!(pub(super) set_arg_re, r"^[-+]?[A-Za-z0-9_=-]*$");
lre!(pub(super) allexport_a_re, r"^[-+][^-]*a");

const DECLARATIONS: [&str; 8] = ["export", "declare", "typeset", "local", "readonly", "integer", "float", "private"];
const OPTION_SETTERS: [&str; 5] = ["set", "shopt", "setopt", "unsetopt", "emulate"];

pub fn declares_git_env(e: &[String]) -> bool {
    e.iter().enumerate().any(|(n, t)| {
        let r = base_name(t).to_lowercase();
        if DECLARATIONS.contains(&r.as_str()) {
            return e[n + 1..].iter().any(|a| {
                if plus_minus_re().is_match(a) {
                    return false;
                }
                match declare_name_re().captures(a).and_then(|c| c.get(1).map(|m| m.as_str().to_string())) {
                    None => true,
                    Some(u) => has_placeholder(&u) || is_git_env(&u),
                }
            });
        }
        OPTION_SETTERS.contains(&r.as_str())
            && e[n + 1..].iter().any(|a| has_placeholder(a) || !set_arg_re().is_match(a) || a.to_lowercase().replace(['_', '-'], "").contains("allexport") || allexport_a_re().is_match(a))
    })
}

pub fn counts_as(name: &str, has_git: bool) -> bool {
    is_git_env(name) || editor_assign(name, has_git)
}

lre!(pub(super) git_text_re, r"\bgit(?:\.exe|\.real|-[a-z][\w-]*)?(?=[\s;&|<>()]|$)", "i");
pub fn text_names_git(t: &str) -> bool {
    git_text_re().is_match(t)
}

lre!(pub(super) git_any_re, r"git", "i");
pub fn text_mentions_git(t: &str) -> bool {
    git_any_re().is_match(t)
}

lre!(pub(super) shell_c_re, r"^(?:-\w*c\w*|\/\/?[ckr]|--(?:session-)?command(?:=.*)?)$", "i");
pub fn shell_command_index(words: &[String]) -> Option<usize> {
    words.iter().position(|n| shell_c_re().is_match(n))
}
