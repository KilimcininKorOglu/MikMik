pub mod argv;
pub mod paths;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::bash_ast::analyze::{analyze, Cmd, Outcome};
use crate::bash_ast::jsre::{checked, re};

use self::argv::*;
use self::paths::{base_name, dir_name, judge_path, Facts, Session};

#[cfg(test)]
thread_local! {
    pub(crate) static FORCED: std::cell::RefCell<Option<HashSet<String>>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn gate(name: &str) -> bool {
    #[cfg(test)]
    if let Some(forced) = FORCED.with(|f| f.borrow().clone()) {
        return forced.contains(name);
    }
    crate::config::growthbook_safe_gate(name, true)
}

#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub message: String,
    pub reason: &'static str,
}

const REDIRECT: &str = "command_redirect";
const SHARED: &str = "shared_git_state";

struct Say<'a> {
    noun: &'static str,
    poss: &'static str,
    root: &'a str,
}

impl Say<'_> {
    fn refuse(&self, b: &str, c: Option<&str>, reason: &'static str) -> Refusal {
        let default = format!("Run the equivalent from {} without the redirect.", self.root);
        let c = c.unwrap_or(&default);
        let tail = if reason == REDIRECT {
            "operations must target its own worktree"
        } else {
            "commands must not rewrite what its worktree shares with the user's own checkout, so this one is refused in every repository"
        };
        Refusal {
            message: format!("{} is isolated in the worktree {}, but this command {b}. Refusing to run it \u{2014} {} git {tail}. {c}", self.noun, self.root, self.poss),
            reason,
        }
    }

    fn plain(&self, b: &str) -> Refusal {
        self.refuse(b, None, REDIRECT)
    }

    fn with(&self, b: &str, c: &str) -> Refusal {
        self.refuse(b, Some(c), REDIRECT)
    }
}

const RSYNC: &str = "RSYNC_CONNECT_PROG";
const SKIPPABLE: &str = "$`{,}\\";

fn names_rsync_prog(text: &str, analysis: &Outcome) -> bool {
    let cleaned: String = text.replace("\\\n", "").chars().filter(|c| *c != '\'' && *c != '"').collect();
    let words: Vec<String> = match analysis {
        Outcome::Simple(s) => s.commands.iter().flat_map(|c| c.argv.iter().map(|a| without_placeholders(a))).collect(),
        Outcome::Complex(_) => vec![],
    };
    let target: Vec<char> = RSYNC.chars().collect();
    let mut found = false;
    'outer: for u in std::iter::once(cleaned).chain(words) {
        let (mut m, mut s) = (0u32, 0u32);
        for i in u.to_uppercase().chars() {
            m |= 1;
            let mut o = 0u32;
            for (h, t) in target.iter().enumerate() {
                if ((m | s) >> h) & 1 == 1 && i == *t {
                    o |= 1 << (h + 1);
                }
            }
            if (o >> target.len()) & 1 == 1 {
                found = true;
                break 'outer;
            }
            if SKIPPABLE.contains(i) {
                s |= m;
            }
            m = o;
        }
    }
    found && gate_rsync()
}

fn env_pairs(c: &Cmd) -> Vec<(String, String)> {
    c.env_vars.iter().map(|v| (v.name.clone(), v.value.clone())).collect()
}

fn count_by<T>(items: impl IntoIterator<Item = T>, f: impl Fn(&T) -> bool) -> usize {
    items.into_iter().filter(|x| f(x)).count()
}

fn unfinished() -> Option<Refusal> {
    Some(Refusal { message: crate::permissions::UNFINISHED_CHECK_MSG.into(), reason: "unfinished_check" })
}

pub fn judge(facts: &Facts, command: &str, cwd: &str, root: &str, agent: bool) -> Option<Refusal> {
    checked(|| judge_inner(facts, &analyze(command), command, cwd, root, agent)).unwrap_or_else(|_| unfinished())
}

pub fn judge_analyzed(facts: &Facts, analysis: &Outcome, t: &str, cwd: &str, r: &str, agent: bool) -> Option<Refusal> {
    checked(|| judge_inner(facts, analysis, t, cwd, r, agent)).unwrap_or_else(|_| unfinished())
}

fn judge_inner(facts: &Facts, analysis: &Outcome, t: &str, cwd: &str, r: &str, agent: bool) -> Option<Refusal> {
    let (noun, poss) = facts.noun(r);
    let say = Say { noun, poss, root: r };
    let split = format!("Split it into plain, separate commands and run them from {r}.");
    let home = facts.home.as_str();
    if names_rsync_prog(t, analysis) {
        return Some(say.with(
            "names RSYNC_CONNECT_PROG (in any letter case, possibly split by quotes, $ expansions, backticks, backslashes or brace lists), which is refused here even as a mere mention because rsync runs its value through the shell with the destination host spliced in, so what it runs cannot be shown not to be git",
            &format!("Rewrite the command so that it does not spell RSYNC_CONNECT_PROG and run it from {r}; a transfer that needs that connection program belongs to a session that is not isolated to a worktree."),
        ));
    }
    let simple = match analysis {
        Outcome::Complex(tc) => {
            let node = tc.node_type.as_deref();
            if node.is_none()
                || matches!(node, Some("PARSE_ABORT" | "ERROR"))
                || (tc.differential && !re(r"^(?:heredoc_redirect|concatenation|word|string)$", "").is_match(node.unwrap_or("")))
            {
                return Some(say.with("is too complex to verify that it stays inside the worktree", &split));
            }
            return text_mentions_git(t).then(|| say.with("names git in a form too complex to verify that it stays inside the worktree", &split));
        }
        Outcome::Simple(s) => s,
    };
    let o = &simple.commands;
    let h: Vec<Option<usize>> = o.iter().map(|b| git_index(&b.argv)).collect();
    let p = h.iter().any(Option::is_some);
    let y = o.iter().any(|b| is_cd(&b.argv));
    let hooks_null = !agent && hooks_path_prefix(t) && count_by(o.iter().flat_map(|b| b.argv.iter()), |b| b.to_lowercase().starts_with("core.hookspath")) == 1;
    let d = o.iter().enumerate().any(|(c, b)| {
        if let Env::Read(g) = env_words(&b.argv, &env_pairs(b)) {
            if !g.env_chdirs.is_empty() {
                return true;
            }
        }
        let Some(w) = h[c] else { return false };
        match globals(&b.argv, w, b.has_unquoted_glob, b.argv_unquoted_glob.as_deref(), hooks_null) {
            Globals::Read(v) => !v.chdirs.is_empty() || !v.pins.is_empty() || v.bare,
            _ => false,
        }
    });
    let mut later = vec![false; o.len()];
    {
        let mut b = false;
        for c in (0..o.len()).rev() {
            b = b || h[c].is_some();
            later[c] = b;
        }
    }
    let mut l = cwd.to_string();
    let mut f: HashMap<String, usize> = HashMap::new();
    let mut k: HashSet<String> = HashSet::new();
    let mut deferred: Option<Refusal> = None;
    let mut program: Option<String> = None;
    for (b, c) in o.iter().enumerate() {
        let g0 = c.argv.first().map_or("", String::as_str);
        if c.has_unquoted_glob && glob_index(g0).is_some() {
            return Some(say.with(
                &format!("spells its command as a glob ({g0}) that bash resolves at runtime, so it can't be verified as anything but git"),
                &format!("Spell the command name out literally and run it from {r}."),
            ));
        }
        // Sourcing an ordinary file is not an indirect invocation of git.
        // Keep the check when it can affect a git command on this line.
        let source_file = matches!(g0, "source" | ".") && !p && !text_mentions_git(t)
            && !c.has_unquoted_glob && c.argv.iter().skip(1).all(|word| !has_placeholder(word));
        if !source_file {
            if let Some(w) = feeds_git(&c.argv) {
                return Some(say.with(&w, &format!("Run git directly with literal arguments from {r}.")));
            }
        }
        if let Some(v) = scalar(&c.argv) {
            return Some(say.with(&v.detail, &v.remedy));
        }
        let hh = if later[b] { eval_before_git(&c.argv) } else { None };
        if let Some(hh) = hh {
            return Some(say.with(
                &format!("runs {} before a git command, whose string payload can't be verified to leave the worktree alone", base_name(&hh)),
                &format!("Run the git command directly, without {}, from {r}.", base_name(&hh)),
            ));
        }
        let env = match env_words(&c.argv, &env_pairs(c)) {
            Env::Opaque(name) => {
                if name.to_uppercase() == "ARGV0" {
                    return Some(say.with(
                        &format!("sets {name}, which changes the name git is started under, so the subcommand git would run can't be verified"),
                        &format!("Run it without {name} from {r}."),
                    ));
                }
                return Some(say.plain(&format!("sets {name}, injecting git configuration whose effect on where git writes can't be verified")));
            }
            Env::Read(e) => e,
        };
        if let Some(u) = &env.env_unmodeled {
            return Some(say.with(
                &format!("runs env with {u}, whose effect on the command it wraps can't be verified"),
                &format!("Run the command without that env flag from {r}."),
            ));
        }
        let n = if simple.uses_assigned_value && !c.argv.is_empty() && !is_unreading(g0) {
            c.env_vars.iter().find(|v| simple.bare_assignment_names.contains(&v.name)).map(|v| v.name.clone())
        } else {
            None
        };
        if let Some(n) = n {
            if (later.get(b + 1) == Some(&true) || (simple.has_loop && p)) && gate_assigned_value() {
                return Some(say.with(
                    &format!("assigns {n} and also sets it in front of a command, on a line that reads an assigned value and names git, so {n}'s value, and where git would run, can't be verified"),
                    &format!("Assign the value to a name other than {n}, and run the command from {r}."),
                ));
            }
        }
        let bi = h[b];
        let parsed = bi.map(|bi| globals(&c.argv, bi, c.has_unquoted_glob, c.argv_unquoted_glob.as_deref(), hooks_null));
        match &parsed {
            Some(Globals::Runtime(rt)) => {
                if rt.contains("{}") && gate_init() {
                    return Some(say.with(
                        &format!("has {{}} among the words right after git ({}), which find -exec fills with a path name when the command runs, so the options git receives can't be verified", show(rt)),
                        &format!("If git is only a search pattern there, search without find -exec (grep -rl git .); otherwise spell git's options and subcommand out literally and run it from {r}."),
                    ));
                }
                return Some(say.with(
                    &format!("has a word at or before git's subcommand that the shell fills in only when the command runs ({}), so the options git receives can't be verified", show(rt)),
                    &format!("Spell git's options and subcommand out literally, quoting any pattern meant for git itself, and run it from {r}."),
                ));
            }
            Some(Globals::WriteGlob(w)) => {
                return Some(say.with(
                    &format!("has a word ({}) that can't be verified before it runs: it may expand, or it's an option this check doesn't know", show(w)),
                    &format!("Write it as a plain value with no `~`, `{{}}`, glob or command output, or leave the option out, and run it from {r}."),
                ));
            }
            Some(Globals::OptOut(od)) => return Some(say.plain_detail(&od.detail, &od.remedy)),
            Some(Globals::InitWord { word, option, behind }) => {
                let l_ = show(word);
                let Some(w) = option else {
                    return Some(say.with(
                        &format!("has a word after git init that is filled in only when the command runs ({l_}), so the options git init receives can't be verified"),
                        &format!("Spell the words after git init out literally (a full path rather than ~ or a variable, no glob pattern) and run it from {r}."),
                    ));
                };
                let Some(x) = behind else {
                    return Some(say.with(
                        &format!("passes {w} to git init, an option that acts on the repository this worktree shares rather than on the worktree"),
                        &format!("Run git init without {w} from {r}."),
                    ));
                };
                let dd = { let s = show(x); if s.is_empty() { "''".to_string() } else { s } };
                return Some(say.with(
                    &format!("has {dd} ahead of git and {l_} after it. A program ahead of git may start git under the name git-init, which would read that word as init's {w}, an option that acts on the repository this worktree shares rather than on the worktree"),
                    &format!("Drop {l_}, or put git first if {dd} just runs git, and run it from {r}."),
                ));
            }
            Some(Globals::Opaque(x)) => {
                return Some(say.plain(&format!("passes {x} to git, injecting configuration whose effect on where git writes can't be verified")));
            }
            _ => {}
        }
        let read = match parsed {
            Some(Globals::Read(read)) => Some(read),
            _ => None,
        };
        if git_indices(&c.argv).len() > 1 {
            return Some(say.with("names git more than once in a single command, which cannot be verified to stay inside the worktree", &format!("Use one git invocation per command and run it from {r}.")));
        }
        let ze = bi.is_some();
        let mut te = l.clone();
        let x_env = !env.env_chdirs.is_empty();
        if env.env_chdirs.len() > 1 {
            return Some(say.plain("passes more than one -C/--chdir to env (last-wins semantics), which cannot be verified"));
        }
        if let Some(j) = env.env_chdirs.first() {
            let q = judge_path(j, &l, false, c.has_unquoted_glob, home);
            if ze {
                match &q {
                    None => return Some(say.plain(&format!("changes directory via env to a location computed at runtime ({j}) before running git"))),
                    Some(q) if facts.escapes(q, r) => return Some(say.plain(&format!("changes directory via env to the shared checkout ({j}) before running git"))),
                    _ => {}
                }
            }
            if let Some(q) = q {
                te = q;
            }
        }
        if is_declaring(&c.argv) {
            if program.is_none() {
                program = env.program_names.first().cloned();
            }
        }
        if re(r"^(?:builtin|command|noglob)$", "").is_match(g0) && is_declaring(&c.argv[1.min(c.argv.len())..]) && gate_a_pub() {
            for w in c.argv.iter().skip(2) {
                if let Some(cap) = re(r"^([A-Za-z_][A-Za-z0-9_]*)=(.*)$", "s").captures(w) {
                    let (name, value) = (cap.get(1).map_or("", |m| m.as_str()), cap.get(2).map_or("", |m| m.as_str()));
                    if untrusted_program_value(name, value) && program.is_none() {
                        program = Some(name.to_string());
                    }
                }
            }
        }
        for q in &env.quiet_names {
            let x = q.name.to_uppercase();
            if k.contains(&x) {
                return Some(say.plain(&format!("re-assigns the exported {}, which can append onto the exported value at runtime", q.name)));
            }
            if q.from_operand && is_declaring(&c.argv) {
                if is_trace_var(&x) {
                    k.insert(x);
                }
                *f.entry(q.name.clone()).or_insert(0) += 1;
            }
        }
        for a in &env.assignments {
            let up = a.name.to_uppercase();
            if !a.from_operand && k.contains(&up) {
                return Some(say.plain(&format!("re-assigns the exported {} with a per-command prefix, which can append onto the exported value at runtime", a.name)));
            }
            if a.from_operand && is_declaring(&c.argv) {
                if k.contains(&up) {
                    return Some(say.plain(&format!("exports {} more than once across the command, which cannot be verified (a += append or double-export)", a.name)));
                }
                k.insert(up.clone());
                *f.entry(a.name.clone()).or_insert(0) += 1;
            }
            let Some(dd) = judge_path(&a.value, &te, y || d || x_env, c.has_unquoted_glob, home) else {
                return Some(say.plain(&format!("sets {} to a location computed at runtime ({}), which can't be verified before it runs", a.name, a.value)));
            };
            if facts.escapes(&dd, r) || (up == "GIT_WORK_TREE" && gate_a_pub() && facts.above_shared(&dd, r)) {
                return Some(say.plain(&format!("sets {} to the shared checkout ({})", a.name, a.value)));
            }
        }
        if later[b] && is_cd(&c.argv) {
            let target = cd_target(&c.argv, home);
            let w = target.as_deref().and_then(|t| judge_path(t, &l, false, c.has_unquoted_glob, home));
            let Some(w) = w else {
                return Some(say.plain("changes directory to a location computed at runtime before running git"));
            };
            if facts.escapes(&w, r) {
                return Some(say.plain(&format!("changes directory to the shared checkout ({}) before running git", target.unwrap_or_default())));
            }
            l = w;
        }
        let Some(read) = read else { continue };
        if (!read.chdirs.is_empty() || !read.pins.is_empty() || read.bare) && c.has_unquoted_glob {
            return Some(say.plain("redirects git through a glob pattern that expands at runtime"));
        }
        let chdirs: Vec<&String> = read.chdirs.iter().filter(|x| !x.is_empty()).collect();
        let ne = y || x_env;
        let mut pdir = te.clone();
        for x in &chdirs {
            let Some(w) = judge_path(x, &pdir, ne, c.has_unquoted_glob, home) else {
                return Some(say.plain(&format!("points git at a directory computed at runtime (-C {x}), which can't be verified before it runs")));
            };
            pdir = w;
        }
        let re_ = gate_a_pub();
        let mut targets: Vec<(String, String)> = Vec::new();
        if !chdirs.is_empty() || x_env {
            targets.push((if x_env { "env -C" } else { "-C" }.into(), pdir.clone()));
        }
        if read.bare {
            targets.push(("--bare".into(), pdir.clone()));
        }
        for (flag, value) in &read.pins {
            let Some(x) = judge_path(value, &pdir, ne, c.has_unquoted_glob, home) else {
                return Some(say.plain(&format!("points git at a repository computed at runtime ({flag} {value}), which can't be verified before it runs")));
            };
            targets.push((flag.clone(), x));
        }
        for (flag, dir) in &targets {
            if facts.escapes(dir, r) || (re_ && flag == "--work-tree" && facts.above_shared(dir, r)) {
                return Some(say.plain(&format!("redirects git to the shared checkout via {flag}")));
            }
        }
        let ie = if agent {
            let words = &c.argv;
            shared_state(words, bi.expect("git index"), read.at, &|n| runtime_or_tilde(words, read.word_globs.as_deref(), c.has_unquoted_glob, n))
        } else {
            None
        };
        if let Some(ie) = ie {
            if deferred.is_none() {
                deferred = Some(say.refuse(&ie.detail, Some(&format!("{} If the task needs it, say so when you report back.", ie.remedy)), SHARED));
            }
        }
        if re_ && facts.above_shared(&pdir, r) {
            return Some(say.plain("runs git from above the shared checkout, where its operands can reach the checkout"));
        }
        if re_ {
            for (flag, value) in &read.writes {
                let stripped = re(r"^(?:\.\/+)+", "").replace_all(value, "");
                let wt = paths::resolve_path(r);
                let from = paths::resolve_path(&pdir);
                let strict = ne
                    || (flag == "--prefix"
                        && (!paths::same_or_inside(&wt, &from) || !paths::same_or_inside(&from, &wt) || !read.pins.is_empty() || !env.assignments.is_empty() || !k.is_empty()));
                let Some(x) = judge_path(&stripped, &pdir, strict, c.has_unquoted_glob, home) else {
                    return Some(say.with(
                        &format!("gives {flag} a path that can't be verified before it runs ({}), and git may write there", show(value)),
                        &format!("Spell out a path under {r} or a scratch directory in full, with no variable, command output, glob, `~`, device or `..`."),
                    ));
                };
                let is_prefix = flag == "--prefix";
                let dd = if is_prefix && !value.is_empty() && !re(r"[\\/]$", "").is_match(value) { dir_name(&x) } else { x };
                if facts.escapes(&dd, r) || (is_prefix && facts.above_shared(&dd, r)) {
                    return Some(say.with(
                        &format!("gives {flag} a path in the shared checkout ({value}), where git would write"),
                        &format!("Write under {r} or a scratch directory instead."),
                    ));
                }
            }
        }
    }
    if p {
        if let Some(tn) = &program {
            return Some(say.with(&format!("exports {tn}, which names a program git would run that can't be verified"), "Run git on a line of its own, without that export."));
        }
    }
    if p || (o.iter().any(|b| declares_git_env(&b.argv)) && gate_declarations()) {
        let mut b: Vec<(String, usize)> = Vec::new();
        for c in &simple.bare_assignment_names {
            if is_git_env(c) || editor_assign(c, p) {
                match b.iter_mut().find(|(n, _)| n == c) {
                    Some(e) => e.1 += 1,
                    None => b.push((c.clone(), 1)),
                }
            }
        }
        for (c, g) in &b {
            if *g > f.get(c).copied().unwrap_or(0) {
                if editor_assign(c, p) {
                    return Some(say.with(&format!("assigns {c}, which names a program git would run that can't be verified"), "Run git on a line of its own, without that assignment."));
                }
                let w = format!("assigns {c}, which redirects git to a repository this guard cannot verify");
                return Some(if !p && is_pinned_var(&c.to_uppercase()) {
                    say.with(&w, &format!("Set {c} where this guard can read its value, on the command that needs it ({c}=<value> <command>) or in an export (export {c}=<value>), and run it from {r}."))
                } else {
                    say.plain(&w)
                });
            }
        }
    }
    if o.iter().any(|b| {
        let c: Vec<String> = b.argv.iter().map(|g| re(r"\.exe$", "").replace_all(&base_name(g).to_lowercase(), "")).collect();
        if is_git(c.first().map_or("", String::as_str)) {
            return false;
        }
        c.iter().enumerate().any(|(w, g)| {
            if !argv::SHELLS.contains(&g.as_str()) && !argv::SHELLS_EXTRA.contains(&g.as_str()) {
                return false;
            }
            let v = &b.argv[w + 1..];
            let hh = shell_command_index(v);
            let payload: Vec<&String> = match hh {
                Some(hh) => v[hh..].iter().collect(),
                None if w == 0 && re(r"^(?:powershell|pwsh)$", "").is_match(g) => v.iter().collect(),
                None => vec![],
            };
            payload.iter().any(|n| text_names_git(if has_placeholder(n) { t } else { n }))
                || (w == 0
                    && v.iter().all(|n| n.starts_with('-'))
                    && re(&format!(r"\|\s*(?:\S*[/\\])?{g}\b|\b{g}\b[^|;&\n]*<<"), "i").is_match(t)
                    && text_names_git(t))
        })
    }) {
        return Some(say.with("hands text naming git to a shell", &format!("Run the plain command from {r}.")));
    }
    deferred
}

impl Say<'_> {
    fn plain_detail(&self, detail: &str, remedy: &str) -> Refusal {
        self.with(detail, remedy)
    }
}

fn hooks_path_prefix(t: &str) -> bool {
    re(r"^(?:cd '[^'\n]*' && )?git -c core\.hooksPath=\/dev\/null ", "").is_match(t)
}

fn is_unreading(word: &str) -> bool {
    matches!(word, ":" | "break" | "continue" | "return" | "exit" | "shift" | "times" | "set" | "export" | "readonly" | "unset")
}

fn gate_a_pub() -> bool {
    gate("tengu_gentle_harbor")
}

fn printable(e: &str) -> String {
    e.chars().map(|c| if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) { ' ' } else { c }).collect()
}

pub fn cwd_refusal(facts: &Facts, dir: &str, root: &str) -> Option<String> {
    checked(|| cwd_refusal_inner(facts, dir, root)).unwrap_or_else(|_| Some(crate::permissions::UNFINISHED_CHECK_MSG.into()))
}

fn cwd_refusal_inner(facts: &Facts, dir: &str, root: &str) -> Option<String> {
    let n = facts.locate(dir, root);
    if !n.escaped {
        return None;
    }
    if n.dir.unresolved() {
        return Some(format!("This command was blocked because its working directory is spelled in a form that cannot be safely resolved (for example through a symlink storing a raw dot segment, a network-share or device-namespace shape, or an unreadable ancestor directory). If the directory is inside the worktree {root}, re-run the command from its direct symlink-free path."));
    }
    if n.dir.skipped && !n.roots.iter().any(|c| c.skipped || c.unresolved()) {
        return Some(format!("This command was blocked because its working directory is network-shaped (a UNC share or /net automount spelling) while the protected checkout is local. If the directory is genuinely inside the worktree {root}, re-run the command from its local, plainly-spelled path."));
    }
    let (noun, poss) = facts.noun(root);
    let other = if facts.host_fence { None } else { other_worktree(&n) };
    if let Some(l) = other {
        let c = printable(root);
        return Some(format!(
            "{noun} is isolated in the worktree {c}, but this command's working directory ({}) is in a different worktree ({}). Refusing to run it there \u{2014} {poss} commands must run inside its own worktree. Re-run the command from {c}.",
            printable(dir),
            printable(&l)
        ));
    }
    let case_note = match (n.dir.canonical.as_deref(), n.worktree.as_ref().and_then(|w| w.canonical.as_deref())) {
        (Some(d), Some(w)) if d.to_lowercase().starts_with(&w.to_lowercase()) && !d.starts_with(w) => {
            format!(" (this path differs from the registered spelling only by letter case \u{2014} respell it to match {root} exactly)")
        }
        _ => String::new(),
    };
    Some(format!(
        "{noun} is isolated in the worktree {root}, but this command's working directory resolved to the shared checkout ({dir}). Refusing to run it there \u{2014} {poss} commands must run inside its worktree. Re-run the command from {root}.{case_note}"
    ))
}

fn other_worktree(n: &paths::Located) -> Option<String> {
    let t = n.dir.canonical.as_deref()?;
    let w = n.worktree.as_ref()?.canonical.as_deref()?;
    if t.to_lowercase() == w.to_lowercase() {
        return None;
    }
    if paths::linked_worktree(t) { paths::git_root(t) } else { None }
}

static AGENT_WORKTREES: Mutex<Option<HashMap<String, PathBuf>>> = Mutex::new(None);

pub fn register_agent_worktree(agent_id: &str, path: &Path) {
    AGENT_WORKTREES.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashMap::new).insert(agent_id.to_string(), path.to_path_buf());
}

fn agent_worktree(agent_id: &str) -> Option<PathBuf> {
    AGENT_WORKTREES.lock().unwrap_or_else(|e| e.into_inner()).as_ref()?.get(agent_id).cloned()
}

pub fn isolation_root(rt: &crate::tools::Runtime) -> Option<(PathBuf, bool)> {
    if let Some(id) = rt.agent_task_id() {
        if let Some(path) = agent_worktree(id) {
            return Some((path, true));
        }
    }
    rt.worktree_session().map(|w| (w.worktree_path, false))
}

pub fn facts(rt: &crate::tools::Runtime) -> Facts {
    let session = rt.worktree_session().map(|w| Session {
        worktree_path: Some(w.worktree_path.to_string_lossy().into_owned()),
        original_cwd: Some(w.original_cwd.to_string_lossy().into_owned()),
        live_launch_anchor: None,
    });
    Facts {
        session,
        process_cwd: std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
        host_fence: crate::runtime_env::var_os("CLAUDE_CODE_HOST_WORKTREE").is_some() || crate::runtime_env::var_os("CLAUDE_CODE_HOST_WORKTREE_FENCE").is_some(),
        home: crate::platform::home_string(),
    }
}

pub fn check_bash(rt: &crate::tools::Runtime, command: &str) -> Option<String> {
    let (root, agent) = isolation_root(rt)?;
    let facts = facts(rt);
    let cwd = rt.cwd();
    let (cwd_s, root_s) = (cwd.to_string_lossy().into_owned(), root.to_string_lossy().into_owned());
    if let Some(message) = cwd_refusal(&facts, &cwd_s, &root_s) {
        return Some(message);
    }
    judge(&facts, command, &cwd_s, &root_s, agent).map(|r| r.message)
}

#[cfg(test)]
mod tests;
