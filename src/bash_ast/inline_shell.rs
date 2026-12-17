use super::analyze::{self, Cmd, Opts, Outcome};
use super::jsre::lre;
use super::perm::*;
use super::perm_flow::{self, Reading};
use super::readonly;
use super::N;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

const FI: &str = "__INLINE_SHELL_VALUE__";
const GUARDED: &str = "${__INLINE_SHELL_GUARDED__:?}";
const ANY_NAME: &str = "*";
const MAX_SCRIPT: usize = 2000;
const MAX_CDS: usize = 8;
const MAX_GROUP_DEPTH: usize = 8;
const MAX_DEPTH: usize = 2;
const BUDGET_READS: i64 = 32;
const BUDGET_CHARS: i64 = 20_000;

pub(super) struct Budget {
    left: i64,
    chars: i64,
    judged: HashMap<String, Perm>,
    asked: HashMap<String, Option<Perm>>,
    command: String,
}

struct Frame {
    depth: usize,
    budget: Rc<RefCell<Budget>>,
    decl: Option<Vec<bool>>,
}

thread_local! {
    static FRAMES: RefCell<Vec<Rc<Frame>>> = const { RefCell::new(Vec::new()) };
}

struct Pop;

impl Drop for Pop {
    fn drop(&mut self) {
        FRAMES.with(|f| f.borrow_mut().pop());
    }
}

fn with_frame<T>(frame: Frame, f: impl FnOnce() -> T) -> T {
    FRAMES.with(|s| s.borrow_mut().push(Rc::new(frame)));
    let _pop = Pop;
    f()
}

fn fresh(command: &str) -> Frame {
    Frame {
        depth: 0,
        budget: Rc::new(RefCell::new(Budget { left: BUDGET_READS, chars: BUDGET_CHARS, judged: HashMap::new(), asked: HashMap::new(), command: command.to_string() })),
        decl: None,
    }
}

pub(super) fn top_level<T>(command: &str, f: impl FnOnce() -> T) -> T {
    with_frame(fresh(command), f)
}

fn current() -> Rc<Frame> {
    FRAMES.with(|s| s.borrow().last().cloned()).unwrap_or_else(|| Rc::new(fresh("")))
}

pub(super) fn declaration_prefix() -> Option<Vec<bool>> {
    FRAMES.with(|s| s.borrow().last().and_then(|f| f.decl.clone()))
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    pub text: String,
    pub cd: bool,
    pub names: Vec<String>,
    pub exports: bool,
    pub unread: bool,
}

impl Entry {
    fn cd(text: String) -> Entry {
        Entry { text, cd: true, names: vec![], exports: false, unread: false }
    }
}

fn unknown_cd() -> Entry {
    Entry::cd(format!("cd \"{FI}\""))
}

fn env_flag(name: &str) -> bool {
    crate::runtime_env::var(name).is_ok_and(|v| matches!(v.trim().to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn sp(e: &str) -> String {
    lre!(re_dir, r"^.*[\\/]", "s");
    lre!(re_exe, r"\.exe$", "i");
    re_exe().replace_all(&re_dir().replace_all(e, ""), "")
}

fn avt(e: &str) -> String {
    lre!(re_version, r"-\d+(?:\.\d+)*$", "");
    re_version().replace_all(&sp(e).to_lowercase(), "")
}

fn shell(e: &str) -> bool {
    matches!(e, "bash" | "sh" | "zsh" | "dash" | "ksh" | "mksh" | "ash" | "hush" | "rbash")
}

fn wrapper(e: &str) -> bool {
    matches!(
        e,
        "sudo" | "doas" | "exec" | "command" | "env" | "nice" | "nohup" | "busybox" | "time" | "timeout" | "stdbuf" | "setsid" | "ionice" | "pkexec" | "runuser" | "eval" | "xargs"
            | "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "coproc"
            | "builtin" | "noglob" | "toybox" | "trap" | "watch" | "flock" | "chroot" | "script"
    )
}

fn c_flag(e: &str) -> bool {
    e.len() > 1 && e.starts_with('-') && e[1..].chars().all(|c| c.is_ascii_alphabetic()) && e.contains('c')
}

fn utf16_len(e: &str) -> usize {
    e.encode_utf16().count()
}

fn split(re: &super::jsre::Re, e: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut at = 0;
    for (start, end) in re.find_all(e) {
        if end == start {
            continue;
        }
        out.push(e[at..start].to_string());
        at = end;
    }
    out.push(e[at..].to_string());
    out
}

fn s4(e: &str, quotes: bool) -> Vec<Vec<String>> {
    lre!(re_quoted, r#"\\[\s\S]|'[^']*'|"(?:[^"\\]|\\.)*""#, "");
    lre!(re_inside, r"[\s;&|()`{}!]", "");
    lre!(re_dup, r"(?<!\d)\d*[<>]&(?:\d+-?|-)(?![^\s;&|()])", "");
    lre!(re_redir, r"(?<!\d)\d*[<>]&|&>>?|>\|", "");
    lre!(re_strip, r#"\$(?=['"])|['"\\]"#, "");
    lre!(re_sep, r"[;&|()`{}\n!]|\$\(", "");
    lre!(re_blank, r"[ \t]+", "");
    lre!(re_assign, r"^\w+\+?=", "");
    lre!(re_redir_word, r"^\d*[<>]", "");
    lre!(re_redir_only, r"^\d*[<>]+$", "");
    let t = if quotes { re_quoted().replace_with(e, |c| { let s = &c[0]; if s.starts_with('\\') { s.to_string() } else { re_inside().replace_all(s, "\0") } }) } else { e.to_string() };
    let t = re_strip().replace_all(&re_redir().replace_all(&re_dup().replace_all(&t, " "), ">"), "");
    split(re_sep(), &t)
        .into_iter()
        .map(|s| {
            let g: Vec<String> = split(re_blank(), &s).into_iter().filter(|w| !w.is_empty()).collect();
            let Some(h) = g.iter().position(|y| !re_assign().is_match(y)) else { return vec![] };
            g.iter().enumerate().filter(|&(r, y)| r >= h && !re_redir_word().is_match(y) && !(r > 0 && re_redir_only().is_match(&g[r - 1]))).map(|(_, y)| y.clone()).collect()
        })
        .collect()
}

pub(super) fn v0e(e: &str) -> Vec<String> {
    lre!(re_word, r#"(?:[^\s'"\\]|\\[\s\S]|'[^']*'|"(?:[^"\\]|\\.)*")+"#, "");
    re_word().find_all(e).into_iter().map(|(a, b)| e[a..b].to_string()).collect()
}

pub(super) fn byt(e: &str) -> bool {
    lre!(re_q, r#"["'\\]"#, "");
    lre!(re_brace, r"^([^{]*)\{([^{}]*)\}(.*)$", "s");
    lre!(re_alt, r",|\.\.", "");
    lre!(re_rm, r"(?:^|/)rm(?:dir)?$", "i");
    let stripped = re_q().replace_all(e, "");
    let Some(c) = re_brace().captures(&stripped) else { return false };
    let (a, mid, b) = (c.get(1).map_or("", |m| m.as_str()), c.get(2).map_or("", |m| m.as_str()), c.get(3).map_or("", |m| m.as_str()));
    split(re_alt(), mid).iter().any(|s| re_rm().is_match(&format!("{a}{s}{b}")))
}

fn ejr(e: &str) -> bool {
    lre!(re_param, r"\$\{[^{}]*\}", "");
    lre!(re_alt, r",|\.\.", "");
    lre!(re_brace, r"^([^{]*)\{([^{}]*)\}(.*)$", "s");
    lre!(re_head, r#"^["']?[/~$]|[{},\\'"]|\.\."#, "");
    lre!(re_tail, r#"[~{},\\'"]"#, "");
    lre!(re_q, r#"["'\\]"#, "");
    lre!(re_part, r"[/~$*?\[]|^\.\.?$|\brm", "");
    lre!(re_empty_side, r#"[$]|^["']?/"#, "");
    let o = re_param().replace_all(e, "$$X");
    let s = o.chars().filter(|&c| c == '{').count();
    if s == 0 || !re_alt().is_match(&o) {
        return false;
    }
    let Some(g) = re_brace().captures(&o) else { return true };
    if s > 1 {
        return true;
    }
    let (h, y, r) = (g.get(1).map_or("", |m| m.as_str()), g.get(2).map_or("", |m| m.as_str()), g.get(3).map_or("", |m| m.as_str()));
    if !re_alt().is_match(y) {
        return false;
    }
    re_head().is_match(h)
        || re_tail().is_match(r)
        || split(re_alt(), y).iter().map(|a| re_q().replace_all(a, "")).any(|a| re_part().is_match(&a) || (a.is_empty() && re_empty_side().is_match(&format!("{h}{r}"))) || byt(e))
}

fn wj(e: &str) -> bool {
    lre!(re_redir_tail, r"\d*[<>].*$", "s");
    lre!(re_rm_word, r"^(?:\w*=)?rm(?:dir)?$", "i");
    lre!(re_rm_list, r"(?:^|,)rm(?:dir)?(?:,|\$)", "i");
    lre!(re_exec, r"^-(?:exec(?:dir)?|ok(?:dir)?)$", "");
    lre!(re_assign_rm, r"^\w+=(?:\S*/)?rm(?:dir)?$", "i");
    let o = |g: &str| re_rm_word().is_match(&sp(&re_redir_tail().replace_all(g, ""))) || re_rm_list().is_match(g);
    let s = |g: &str| wrapper(&sp(g).to_lowercase());
    s4(e, true).iter().chain(s4(e, false).iter()).any(|g| {
        g.iter().enumerate().any(|(y, h)| o(h) && g.iter().enumerate().any(|(a, r)| a != y && (s(r) || c_flag(r) || re_exec().is_match(r))))
            || g.iter().enumerate().any(|(y, h)| (o(h) || h.starts_with('$')) && (y == 0 || s(&g[y - 1])))
            || g.iter().any(|h| re_assign_rm().is_match(h))
    }) || v0e(e).iter().any(|w| byt(w))
}

fn strict_off() -> bool {
    !env_flag("CLAUDE_CODE_STRICT_INLINE_SHELL_RM_PROMPT")
}

fn j0e(texts: &[&str]) -> bool {
    !strict_off() || texts.iter().any(|o| perm_flow::rm_like(o) || perm_flow::escape_codes(o))
}

fn kxn(e: &str) -> bool {
    lre!(re_q, r#"\$(?=['"])|['"\\]"#, "");
    lre!(re_brace, r"\{[^{}\s]*(?:,|\.\.)", "");
    lre!(re_rm, r"(?:^|[^\w.-])rm(?:dir)?(?![\w.-])", "i");
    lre!(re_exp_cmd, r"(?:^|[;&|(){}\n`!])[^\S\n]*(?:\w+\+?=\S*[^\S\n]+)*\$", "");
    let o = re_q().replace_all(e, "");
    re_brace().is_match(&o) || re_rm().is_match(&o) || re_exp_cmd().is_match(&o)
}

fn ban(e: &str) -> bool {
    lre!(re_a, r"\bfunction\b|\balias\b|\bIFS\b|\w\s*\(\s*\)|(?:^|[\s;&|(){}])(?:argv|[0-9]+)(?:\[[^\]]*\])?=|(?:^|[\s;&|(){}!])set\s[^;&|\n]*(?:\$\(|`)", "");
    lre!(re_builtin, r"^(?:shift|source|\.|eval|trap)$", "");
    lre!(re_var_cmd, r"^\$(?!\{?[0-9@*#])", "");
    lre!(re_flag_or_num, r"^(?:-|\d+$)", "");
    lre!(re_pm, r"^[-+]", "");
    lre!(re_o_end, r"[oO]$", "");
    re_a().is_match(e)
        || s4(e, true).iter().any(|o| {
            o.iter().enumerate().any(|(g, s)| {
                o[..g].iter().all(|h| wrapper(h) || re_flag_or_num().is_match(h))
                    && (re_builtin().is_match(s)
                        || re_var_cmd().is_match(s)
                        || (s == "set" && o[g + 1..].iter().enumerate().any(|(y, h)| h == "-" || h == "--" || (!re_pm().is_match(h) && !re_o_end().is_match(if y == 0 { "" } else { &o[g + y] })))))
            })
        })
}

struct Script {
    script: String,
    judged: Option<String>,
    home_written: bool,
}

fn without_ifs_reads(r: &str) -> String {
    lre!(re_ifs_read, r#"(?:^|(?:[;&|({]|(\n))\s*)(?:(?:do|then|else|elif|if|while|until)\s+)?IFS=(?:'[^']*'|"[^"]*"|[^\s;&|'"\\])*[ \t]+read\b"#, "");
    lre!(re_blank_tail, r"[^\S\n]*$", "");
    let mut out = String::with_capacity(r.len());
    let mut at = 0;
    let mut pos = 0;
    while pos <= r.len() {
        let Some(c) = re_ifs_read().captures_from(r, pos) else { break };
        let whole = c.get(0).unwrap();
        // `\n(?<!\n[^\S\n]*\n)`: a newline right after a blank line does not start one.
        if let Some(nl) = c.get(1) {
            let before = re_blank_tail().replace_all(&r[..nl.start()], "");
            if before.ends_with('\n') {
                pos = nl.start() + 1;
                continue;
            }
        }
        out.push_str(&r[at..whole.start()]);
        out.push_str(" read");
        at = whole.end();
        pos = if whole.end() == whole.start() { whole.end() + r[whole.end()..].chars().next().map_or(1, char::len_utf8) } else { whole.end() };
    }
    out.push_str(&r[at..]);
    out
}

fn tjr(e: &[String], home: &str) -> Option<Script> {
    lre!(re_bash, r"^(?:r?ba)?sh$", "");
    lre!(re_opt, r"^[-+].", "");
    lre!(re_long, r"^--?(?:login|posix|noprofile|norc|noediting|verbose|restricted|debugger|dump-(?:po-)?strings|wordexp|pretty-print|help|version|(rcfile|init-file))$", "");
    lre!(re_bash_bad, r"[^abcefhiklmnoprstuvxBCDEHIOPT]", "");
    lre!(re_ksh, r"ksh$", "");
    lre!(re_ksh_o, r"[oO].", "");
    lre!(re_c_cluster, r"^-[A-Za-z]*c", "");
    lre!(re_alias, r"\balias\b", "");
    lre!(re_ifs, r"\bIFS\b", "");
    lre!(re_zsh, r"(?:^|[\s;&|(){}])=(?!=)\S|\$\{?\w+\}?(?::[htrelquQxsaAcP&]|\[)|\bargv\b|\$(?:[=~^]|\{[=~^(])|\(:", "");
    lre!(re_positional, r"\$(?:\{[!#@*0-9]|[#@*0-9])", "");
    lre!(re_plain, r"^[\w./@%+=:,*?\[\]!^{} \t\n-]*$", "");
    lre!(re_tilde, r"^~(?=/|$)", "");
    lre!(re_tn, r"[\t\n]", "");
    lre!(re_odd_positional, r"\$\{(?![0-9]+(?:\}|:?\?[^}$`]*\})|[@*#]\})[!#@*0-9]", "");
    lre!(re_word_char, r"\w", "");
    lre!(re_glob_space, r"[\s*?\[]", "");
    lre!(re_q, r#"["'\\]"#, "");
    lre!(re_escape, r"\\[\s\S]", "");
    lre!(re_subst, r#"\\[\s\S]|"\$\{?@\}?"|\$\{([0-9]+)(:?)\?[^}]*\}|\$(?:\{([0-9]+|[@*#])\}|([0-9@*#]))"#, "");
    let words: &[String] = if matches!(avt(e.first().map_or("", |s| s)).as_str(), "busybox" | "toybox") && shell(&avt(e.get(1).map_or("", |s| s))) { &e[1..] } else { e };
    let o = words.first().cloned().unwrap_or_default();
    let s = words.get(1..).unwrap_or(&[]);
    let name = avt(&o);
    if !shell(&name) {
        return None;
    }
    let bashlike = re_bash().is_match(&name);
    let (mut g, mut h, mut y) = (false, false, 0usize);
    while y < s.len() {
        let je = &s[y];
        if je == "-" || je == "--" {
            y += 1;
            break;
        }
        if !re_opt().is_match(je) {
            break;
        }
        let tt = if bashlike { re_long().captures(je) } else { None };
        if let Some(tt) = tt {
            y += usize::from(tt.get(1).is_some());
        } else if je.starts_with("--") {
            h = true;
        } else {
            h = h || (bashlike && re_bash_bad().is_match(&je[1..])) || (re_ksh().is_match(&name) && re_ksh_o().is_match(je));
            g = g || (je.starts_with('-') && je.contains('c'));
            y += je.chars().filter(|&c| c == 'o' || c == 'O').count();
        }
        y += 1;
    }
    if h {
        return s.iter().any(|je| re_c_cluster().is_match(je)).then(|| Script { script: s.join(" "), judged: None, home_written: false });
    }
    let r = s.get(y)?;
    if !g {
        return None;
    }
    let unreadable = |script: &str| Script { script: script.to_string(), judged: None, home_written: false };
    if utf16_len(r) > MAX_SCRIPT {
        return Some(unreadable(r));
    }
    if v0e(r).iter().any(|w| ejr(w)) || re_alias().is_match(r) || re_ifs().is_match(&without_ifs_reads(r)) || (name == "zsh" && re_zsh().is_match(r)) {
        return Some(unreadable(r));
    }
    let a = home.to_string();
    let u = if a.contains('\\') { "$HOME".to_string() } else { a.clone() };
    let mut z = false;
    let zf = |je: &str, tt: Option<char>| je.ends_with("$HOME") && tt.is_some_and(|c| re_word_char().is_match(c.encode_utf8(&mut [0; 4])));
    let te = |je: Option<String>, z: bool| {
        let judged = if z && (re_glob_space().is_match(&a) || je.as_deref().is_some_and(|j| re_q().replace_all(&j.split("$HOME").collect::<String>(), "").contains("HOME"))) { None } else { je };
        Script { script: r.clone(), judged, home_written: z }
    };
    let mut ue = r.clone();
    if u != a && r.contains(&a) {
        let parts: Vec<&str> = r.split(a.as_str()).collect();
        if r.contains('\'') || parts[1..].iter().any(|tt| zf(&u, tt.chars().next())) || parts[..parts.len() - 1].iter().any(|tt| tt.ends_with('\\')) {
            return Some(Script { script: r.clone(), judged: None, home_written: z });
        }
        ue = parts.join(&u);
        z = true;
    }
    if !re_positional().is_match(r) {
        return Some(te(Some(ue), z));
    }
    let le: Vec<String> = std::iter::once(s.get(y + 1).cloned().unwrap_or_else(|| o.clone())).chain(s.iter().skip(y + 2).cloned()).collect();
    let plain = |je: &str| re_plain().is_match(je);
    let mut ze: Vec<Option<String>> = Vec::with_capacity(le.len());
    for je in &le {
        let tt = if re_tilde().is_match(je) {
            Some(je[1..].to_string())
        } else if u != a && (*je == a || je.starts_with(&format!("{a}\\")) || je.starts_with(&format!("{a}/"))) {
            Some(je[a.len()..].replace('\\', "/"))
        } else {
            None
        };
        ze.push(match tt {
            None if je.starts_with('~') => None,
            None => Some(if plain(je) { re_tn().replace_all(je, " ") } else { FI.to_string() }),
            Some(tt) => {
                z = z || u != a;
                Some(if plain(&if u == a { format!("{a}{tt}") } else { tt.clone() }) { re_tn().replace_all(&format!("{u}{tt}"), " ") } else { FI.to_string() })
            }
        });
    }
    if re_odd_positional().is_match(r) || r.contains('\'') || ban(r) || ze.iter().any(Option::is_none) {
        return Some(te(None, z));
    }
    let ze: Vec<String> = ze.into_iter().flatten().collect();
    let mut ve = true;
    let qe = re_subst().replace_with(&ue, |c| {
        let je = &c[0];
        let bt = c.get(0).unwrap().start();
        let next = ue[bt + je.len()..].chars().next();
        let mut jt = |rn: String| {
            ve = ve && !zf(&rn, next);
            rn
        };
        if je.starts_with('"') {
            let rn = re_escape().replace_all(&ue[..bt], "");
            ve = ve && rn.matches('"').count() % 2 == 0;
            return ze[1..].iter().map(|xt| format!("\"{xt}\"")).collect::<Vec<_>>().join(" ");
        }
        if let Some(tt) = c.get(1) {
            let colon = c.get(2).is_some_and(|m| !m.as_str().is_empty());
            return match tt.as_str().parse::<usize>().ok().and_then(|i| ze.get(i)) {
                None => GUARDED.to_string(),
                Some(rn) if rn.is_empty() || rn == FI => {
                    if colon {
                        GUARDED.to_string()
                    } else {
                        rn.clone()
                    }
                }
                Some(rn) => jt(rn.clone()),
            };
        }
        let Some(lt) = c.get(3).or_else(|| c.get(4)).map(|m| m.as_str()) else { return je.to_string() };
        match lt {
            "#" => (le.len() - 1).to_string(),
            "@" | "*" => {
                ve = ve && le.len() <= 2;
                let v = ze.get(1).cloned().unwrap_or_default();
                ve = ve && !zf(&v, next);
                v
            }
            n => jt(n.parse::<usize>().ok().and_then(|i| ze.get(i)).cloned().unwrap_or_default()),
        }
    });
    let judged = (ve && !ban(&qe)).then_some(qe);
    Some(te(judged, z))
}

fn njr(e: &str, o: &[Cmd]) -> Option<Entry> {
    lre!(re_assign, r"(?:^|\s)([A-Za-z_]\w*)\+?=", "");
    lre!(re_decl, r"^(?:export|unset|declare|typeset|readonly|local)$", "");
    lre!(re_f, r"^-\w*f", "");
    lre!(re_v, r"^-\w*v", "");
    lre!(re_x, r"^-\w*x", "");
    lre!(re_value, r"=.*$", "s");
    let Some(s) = o.first() else {
        let names = re_assign().captures_all(e).into_iter().filter_map(|c| c.get(1).copied().flatten().map(|(a, b)| e[a..b].to_string())).collect();
        return Some(Entry { text: e.to_string(), cd: false, names, exports: false, unread: false });
    };
    if o.len() > 1 {
        return None;
    }
    let g = s.argv.first().map(String::as_str).unwrap_or("");
    let h = s.argv.get(1..).unwrap_or(&[]);
    if perm_flow::cd_command(&s.text) {
        return Some(Entry { text: e.to_string(), cd: true, names: vec![], exports: false, unread: false });
    }
    if !re_decl().is_match(g) {
        return None;
    }
    let names = if g == "unset" && h.iter().any(|y| re_f().is_match(y)) && !h.iter().any(|y| re_v().is_match(y)) {
        vec![]
    } else {
        h.iter()
            .filter(|y| !y.starts_with('-'))
            .map(|y| {
                let r = re_value().replace_all(y, "");
                match r.strip_suffix('+') {
                    Some(n) => n.to_string(),
                    None => r,
                }
            })
            .collect()
    };
    Some(Entry { text: e.to_string(), cd: false, names, exports: g == "export" || g == "unset" || h.iter().any(|y| re_x().is_match(y)), unread: false })
}

struct Sep {
    after: i64,
    ty: String,
}

fn has_error(n: &N) -> bool {
    n.ty == "ERROR" || n.children.iter().any(has_error)
}

fn wxn(e: &str, o: usize) -> Option<Vec<Sep>> {
    let analyze::Parsed::Tree(s) = analyze::parse_command(e) else { return None };
    if e.is_empty() || s.ty != "program" || has_error(&s) {
        return None;
    }
    let sep = |n: &N| matches!(n.ty.as_str(), "&&" | "||" | "|" | ";" | "&" | "|&" | "\n");
    fn walk(a: &N, g: &mut Vec<Sep>, h: &mut i64, sep: &dyn Fn(&N) -> bool) {
        if sep(a) {
            g.push(Sep { after: *h - 1, ty: a.ty.clone() });
        } else if a.ty == "redirected_statement" {
            for c in a.children.iter().filter(|u| !u.ty.ends_with("_redirect")) {
                walk(c, g, h, sep);
            }
        } else if matches!(a.ty.as_str(), "program" | "list" | "pipeline") {
            let mut u = false;
            for z in a.children.iter().filter(|z| z.ty != "comment") {
                if u && !sep(z) {
                    g.push(Sep { after: *h - 1, ty: "\n".into() });
                }
                walk(z, g, h, sep);
                u = !sep(z);
            }
        } else if a.ty != "comment" {
            *h += 1;
        }
    }
    let (mut g, mut h) = (Vec::new(), 0i64);
    walk(&s, &mut g, &mut h, &sep);
    (h == o as i64).then_some(g)
}

fn ojr(env: &Env, e: &str, o: &Entry, s: &[String]) -> Option<String> {
    lre!(re_cd_flag, r"^(?:-[A-Za-z]*[CDiR]|--(?:chdir|login|chroot))", "");
    lre!(re_cd_wrapper, r"^(?:unshare|nsenter|chroot|pkexec|runuser|su)$", "");
    if s.iter().any(|a| re_cd_flag().is_match(a) || re_cd_wrapper().is_match(&sp(a))) {
        return None;
    }
    let h = readonly::le(e);
    let y = wxn(e, h.len())?;
    if h.first().map(|t| t.trim()) != Some(o.text.as_str()) || y.iter().any(|a| a.ty != "&&") {
        return None;
    }
    match analyze::analyze(&o.text) {
        Outcome::Simple(r) if r.commands.len() == 1 => perm_flow::fyt(&r.commands[0], &env.cwd, env),
        _ => None,
    }
}

fn removal(p: &Perm) -> Option<&Reason> {
    wi(&p.reason, &|r| matches!(r, Reason::Safety { breaker: Some(b), .. } if b == "dangerousRemoval"))
}

fn rjr(e: Perm) -> Perm {
    lre!(re_placeholder, r"__INLINE_SHELL_|__CMDSUB", "");
    if e.b != B::Ask {
        return e;
    }
    let Some(Reason::Safety { reason, approvable, breaker, also, removal_rule }) = &e.reason else { return e };
    if !re_placeholder().is_match(&format!("{}{}", e.message, reason)) {
        return e;
    }
    let reason = Reason::Safety {
        reason: "Dangerous rm operation in a shell -c script, on a target built from a value known only when it runs".into(),
        approvable: *approvable,
        breaker: breaker.clone(),
        also: also.clone(),
        removal_rule: *removal_rule,
    };
    Perm {
        message: "Dangerous rm operation in a shell -c script: its target is built from a variable or command output known only when it runs, and if that is empty the rm can reach a directory like / or your home directory. This requires explicit approval and cannot be auto-allowed by permission rules. Pass a literal path, or guard the value with ${NAME:?}.".into(),
        reason: Some(reason),
        ..e
    }
}

fn w0e(denied: bool, rule_denied: bool) -> Perm {
    let mut p = Perm::new(
        B::Ask,
        if denied {
            "A permission rule denies a command inside this shell -c script, so Claude Code could not check it for dangerous removals. Approving runs the whole script, including that command."
        } else {
            "This command passes a shell -c script that runs rm, and Claude Code could not check the script for dangerous removals. Approve only if you have read the script."
        },
    );
    p.reason = Some(Reason::Safety {
        reason: if denied { "A permission rule denies a command in this shell -c script" } else { "This shell -c script runs rm and could not be checked" }.into(),
        approvable: false,
        breaker: Some("dangerousRemoval".into()),
        also: vec![],
        removal_rule: Some(if rule_denied { "inline_shell_denied" } else { "inline_shell_unchecked" }),
    });
    p.suggestions = Some(vec![]);
    p
}

fn unreadable_ask(p: &Perm) -> bool {
    p.b == B::Ask && matches!(&p.reason, Some(Reason::Other { miss: Some(m), .. }) if matches!(*m, "too-complex" | "semantics" | "multi-cd" | "shell-operators" | "cd-git-compound" | "process-substitution" | "loop-later-pass" | "loop-network-word"))
}

fn reading_key(a: Option<Reading>) -> &'static str {
    match a {
        None => "undefined",
        Some(Reading::Read) => "read",
        Some(Reading::Refused) => "refused",
    }
}

fn declaration_names(un: &str) -> Option<(usize, Option<Vec<bool>>)> {
    let first = analyze::analyze(un);
    let diverges = match &first {
        Outcome::Complex(tc) => tc.divergent_shape,
        Outcome::Simple(s) => !analyze::check_argv(&s.commands, true, Some(s.has_loop)).ok,
    };
    let reading = if diverges { analyze::analyze_with(un, &Opts { reads_divergent_shapes: true, ..Default::default() }) } else { first };
    match reading {
        Outcome::Simple(s) => s.declaration_prefixes.map(|n| (n, s.declaration_prefix_bash_keeps)),
        Outcome::Complex(_) => None,
    }
}

fn declaration_readings(n: usize, keeps: Option<&[bool]>) -> (Vec<Vec<bool>>, bool) {
    if n <= 3 {
        return ((0..1usize << n).map(|s| (0..n).map(|o| (s >> o) & 1 == 1).collect()).collect(), true);
    }
    let mut r: Vec<Vec<bool>> = vec![vec![false; n], vec![true; n]];
    if n <= 8 {
        for i in 0..n {
            r.push((0..n).map(|s| s == i).collect());
        }
    }
    if let Some(t) = keeps.filter(|t| t.len() == n) {
        if !r.iter().any(|i| i.as_slice() == t) {
            r.push(t.to_vec());
        }
    }
    (r, false)
}

struct Reread {
    before: Vec<String>,
    own: bool,
    from: usize,
}

fn dollar_an(env: &Env, input: &str, a: Option<Reading>, e: &Cmd, o: &[Entry], after_flag: bool) -> Option<Perm> {
    lre!(re_assign_word, r"^([A-Za-z_]\w*)=(.*)$", "s");
    lre!(re_plain_value, r"^[\w./@%+=:,-]*$", "");
    lre!(re_var_use, r"\$\{?([A-Za-z_]\w*)", "");
    lre!(re_preserve, r"^(?:-\w*E\w*|--preserve-env)$", "");
    lre!(re_exec_c, r"^-\w*c", "");
    lre!(re_env_clear, r"^(?:-\w*[iu]\w*|-|--i\S*|--u\S*)$", "");
    lre!(re_unexport, r"^(?:export(?:\s+-\w+)*\s+-\w*n\w*|(?:declare|typeset)(?:\s+[-+]\w+)*\s+\+\w*x\w*)(?:\s|$)", "");
    lre!(re_home_export, r"^export HOME\+?=", "");
    lre!(re_cd_word, r"^(?:cd|pushd|popd|chdir)$", "");
    lre!(re_placeholders, r"__CMDSUB_OUTPUT__|__CMDSUB__|__INLINE_SHELL_VALUE__", "");
    let frame = current();
    let depth = frame.depth;
    let mut z: Vec<String> = e.argv.clone();
    if let Some(first) = z.first_mut() {
        *first = sp(first);
    }
    let zw = super::rules::command_words(&readonly::gz(&z), false);
    let te = tjr(&zw, &env.home)?;
    if !(kxn(te.judged.as_deref().unwrap_or(&te.script)) || te.script.contains("$'")) {
        return None;
    }
    let ue: Vec<String> = z[..z.len().saturating_sub(zw.len())].to_vec();
    let le = |xt: &[String]| -> Vec<String> {
        xt.iter()
            .filter_map(|en| {
                let c = re_assign_word().captures(en)?;
                let (name, value) = (c.get(1)?.as_str(), c.get(2).map_or("", |m| m.as_str()));
                Some(format!("export {name}={}", if re_plain_value().is_match(value) { value } else { FI }))
            })
            .collect()
    };
    let mut se: Vec<(String, bool)> = Vec::new();
    for v in &e.env_vars {
        let appends = v.is_append;
        match if appends { se.iter_mut().rev().find(|(w, _)| w.starts_with(&format!("{}=", v.name))) } else { None } {
            Some(ut) => ut.0.push_str(&v.value),
            None => se.push((format!("{}={}", v.name, v.value), appends)),
        }
    }
    let pe: Vec<String> = se.iter().flat_map(|(w, appends)| le(std::slice::from_ref(w)).into_iter().map(move |hn| if *appends { hn.replacen('=', "+=", 1) } else { hn })).collect();
    let ze = le(&ue);
    let ve: HashSet<String> = re_var_use().captures_all(&te.script).into_iter().filter_map(|c| c.get(1).copied().flatten().map(|(a, b)| te.script[a..b].to_string())).collect();
    let qe: Vec<&Entry> = o.iter().filter(|x| x.cd).collect();
    let je = if qe.len() == 1 && !after_flag { ojr(env, input, qe[0], &ue) } else { None };
    let tt: Vec<String> = if je.is_some() {
        vec![]
    } else if qe.len() > 1 {
        vec![format!("cd \"{FI}\"")]
    } else {
        qe.iter().map(|x| x.text.clone()).collect()
    };
    let zz: Vec<&Entry> = o.iter().filter(|x| x.names.iter().any(|en| ve.contains(en) || (en == ANY_NAME && !ve.is_empty()))).collect();
    let st: HashSet<&String> = zz.iter().filter(|x| x.exports).flat_map(|x| x.names.iter()).collect();
    let mut kt = vec![Reread { before: tt.iter().cloned().chain(zz.iter().map(|x| x.text.clone())).collect(), own: true, from: 0 }];
    if zz.iter().any(|x| !x.exports && x.names.iter().any(|en| !st.contains(en))) {
        kt.push(Reread { before: tt.iter().cloned().chain(zz.iter().filter(|x| x.exports).map(|x| x.text.clone())).collect(), own: true, from: 0 });
    }
    let bt: Option<usize> = ue.iter().enumerate().fold(None, |xt, (hn, en)| {
        let flags: Vec<&String> = ue[hn + 1..].iter().take_while(|cn| cn.starts_with('-')).collect();
        let rest = &ue[hn + 1..];
        let n = sp(en);
        let clears = (matches!(n.as_str(), "sudo" | "doas") && !flags.iter().any(|cn| re_preserve().is_match(cn)))
            || n == "pkexec"
            || (n == "exec" && rest.iter().any(|cn| re_exec_c().is_match(cn)))
            || (n == "env" && rest.iter().any(|cn| re_env_clear().is_match(cn)));
        if clears { Some(hn) } else { xt }
    });
    if (!zz.is_empty() || !pe.is_empty() || !ze.is_empty()) && (bt.is_some() || zz.iter().any(|x| re_unexport().is_match(&x.text))) {
        kt.push(Reread { before: tt.clone(), own: bt.is_none(), from: bt.map_or(0, |b| b + 1) });
    }
    if after_flag && (!tt.is_empty() || !zz.is_empty()) {
        kt.push(Reread { before: vec![], own: true, from: 0 });
    }
    let lt = if perm_flow::k0e(input) { " && " } else { " ; " };
    let judged_cds = te.judged.as_deref().map_or(0, |j| s4(j, true).into_iter().flatten().filter(|xt| re_cd_word().is_match(&sp(xt))).count());
    let mut jt = te.judged.is_none()
        || (te.home_written && (pe.iter().chain(ze.iter()).any(|xt| re_home_export().is_match(xt)) || o.iter().any(|xt| xt.names.iter().any(|n| n == "HOME"))))
        || zz.iter().any(|xt| xt.unread)
        || depth >= MAX_DEPTH
        || te.judged.as_deref().is_some_and(|j| utf16_len(j) > MAX_SCRIPT)
        || judged_cds > MAX_CDS;
    let mut rn = false;
    let script = te.judged.clone().unwrap_or_default();
    let cwd = je.clone().unwrap_or_else(|| env.cwd.clone());
    let inner_env = env.with_cwd(&cwd);
    if !jt {
        for Reread { before, own, from } in &kt {
            let parts: Vec<String> = before.iter().cloned().chain(if *own { pe.clone() } else { vec![] }).chain(le(ue.get(*from..).unwrap_or(&[]))).chain(std::iter::once(script.clone())).collect();
            let un = re_placeholders().replace_with(&parts.join(lt), |c| if &c[0] == "__CMDSUB__" { "$(__CMDSUB__)".to_string() } else { format!("${{{FI}}}") });
            let key = format!("{depth}\n{}\n{cwd}\n{un}", reading_key(a));
            let cached = frame.budget.borrow().judged.get(&key).cloned();
            let judged = match cached {
                Some(p) => p,
                None => {
                    let parsed = analyze::parse_command(&un);
                    {
                        let mut b = frame.budget.borrow_mut();
                        if b.left <= 0 || b.chars < utf16_len(&un) as i64 || matches!(parsed, analyze::Parsed::Abort) {
                            jt = true;
                            break;
                        }
                        b.left -= 1;
                        b.chars -= utf16_len(&un) as i64;
                    }
                    let run = |decl: Option<Vec<bool>>| with_frame(Frame { depth: depth + 1, budget: frame.budget.clone(), decl }, || perm_flow::x0e(&inner_env, &un, None, 0));
                    let mut xo = run(None);
                    let (readings, exhaustive) = match declaration_names(&un) {
                        None => (vec![], true),
                        Some((n, keeps)) => declaration_readings(n, keeps.as_deref()),
                    };
                    jt = jt || !exhaustive;
                    for co in readings {
                        if removal(&xo).is_some() {
                            break;
                        }
                        {
                            let mut b = frame.budget.borrow_mut();
                            if b.left <= 0 {
                                jt = true;
                                break;
                            }
                            b.left -= 1;
                        }
                        let complex = !un.is_empty() && matches!(parsed, analyze::Parsed::Tree(_)) && matches!(analyze::analyze_with(&un, &Opts { declaration_prefix: Some(co.clone()), ..Default::default() }), Outcome::Complex(_));
                        let bo = run(Some(co));
                        jt = jt || unreadable_ask(&bo) || complex;
                        if bo.b == B::Deny || removal(&bo).is_some() {
                            xo = bo;
                        }
                    }
                    frame.budget.borrow_mut().judged.insert(key, xo.clone());
                    xo
                }
            };
            let keyed_removal = matches!(&judged.reason, Some(Reason::Sub { reasons, .. }) if reasons.iter().any(|(k, _)| k.ends_with(" (removal)")));
            if judged.b == B::Ask || keyed_removal {
                if let Some(cn) = removal(&judged) {
                    let found = if matches!(&judged.reason, Some(Reason::Safety { .. })) {
                        judged.clone()
                    } else {
                        let Reason::Safety { reason, .. } = cn else { unreachable!() };
                        let mut p = Perm::new(B::Ask, reason.clone());
                        p.reason = Some(cn.clone());
                        p
                    };
                    return Some(rjr(found));
                }
            }
            rn = rn || judged.b == B::Deny;
        }
    }
    let text = te.judged.as_deref().unwrap_or(&te.script);
    let command = frame.budget.borrow().command.clone();
    (wj(text) && ((rn && !jt) || (jt && j0e(&[command.as_str(), text])))).then(|| w0e(rn && !jt, rn))
}

pub(super) fn z0e(env: &Env, input: &str, e: &str, a: Option<Reading>, s: &[Entry], g: &[Cmd]) -> Option<Perm> {
    lre!(re_decl, r"\b(?:export|declare|typeset|readonly|local)\b", "");
    if env_flag("CLAUDE_CODE_DISABLE_INLINE_SHELL_RM_PROMPT") {
        return None;
    }
    let frame = current();
    let decl = match &frame.decl {
        Some(d) => d.iter().map(|b| b.to_string()).collect::<Vec<_>>().join(","),
        None => "undefined".into(),
    };
    let key = format!("{}\n{}\n{decl}\n{}\n{}\n{e}", frame.depth, reading_key(a), env.cwd, s.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n"));
    if let Some(hit) = frame.budget.borrow().asked.get(&key) {
        return hit.clone();
    }
    let mut prefix = s.to_vec();
    let mut y = wht(env, input, e, a, &mut prefix, g, false, false, 0, false);
    if y.is_none() && re_decl().is_match(e) {
        let mut prefix = s.to_vec();
        y = wht(env, input, e, a, &mut prefix, g, true, false, 0, false);
    }
    frame.budget.borrow_mut().asked.insert(key, y.clone());
    y
}

#[allow(clippy::too_many_arguments)]
fn wht(env: &Env, input: &str, e: &str, a: Option<Reading>, s: &mut Vec<Entry>, g: &[Cmd], h: bool, y: bool, r: usize, share: bool) -> Option<Perm> {
    lre!(re_quoted, r#"\\[\s\S]|'[^']*'|"(?:[^"\\]|\\.)*""#, "");
    lre!(re_dup, r"[<>]&|&>", "");
    lre!(re_bg_set, r"(?:^|[;|&\n][^\S\n]*)(?:export|unset|declare|typeset|readonly|local|cd|pushd|popd|[A-Za-z_]\w*\+?=)[^;|&\n]*&(?!&)", "");
    lre!(re_andor, r"\|\||&&", "");
    lre!(re_pipe_bg, r"[|&]", "");
    lre!(re_cd_word, r"^(?:cd|pushd|popd|chdir)$", "");
    lre!(re_cd_any, r"\b(?:cd|pushd|popd|chdir)\b", "");
    lre!(re_dynamic, r"\$\(|`|\$\{?IFS\b", "");
    lre!(re_sets_any, r"\beval\b|\bprintf\b[^;&|\n]*\s-v|\b(?:read|declare|typeset|local|export|readonly|mapfile|readarray|getopts)\b[^;&|\n]*\$|\b(?:declare|typeset|local)\b[^;&|\n]*\s-\w*n|\$\{!?[A-Za-z_]\w*:{0,2}=|\$\(\(", "");
    lre!(re_sets_any_unquoted, r"\bprintf\b[^;&|\n]*\s-v|\b(?:unset|export|declare|typeset|local|readonly)\b[^;&|\n]*\$", "");
    lre!(re_q, r#"["'\\]"#, "");
    lre!(re_var, r"\$\{?[A-Za-z_]\w*", "");
    lre!(re_name, r"[A-Za-z_]\w*", "");
    lre!(re_group_tail, r";?\s*\}$", "");
    lre!(re_group_end, r";?\s*[)}]$", "");
    lre!(re_bg, r"&(?!&)", "");
    lre!(re_bg_strip, r"&&|[<>]&|&>", "");
    lre!(re_sets_start, r"^(?:[A-Za-z_]\w*\+?=|(?:cd|pushd|popd|chdir|export|unset|declare|typeset|readonly|local)\b)", "");
    lre!(re_esc_ntr, r"\\[ntr]", "");
    lre!(re_nameref, r#"^(?:[A-Za-z_]\w*\+?=(?:'[^']*'|"[^"]*"|[^\s'"])*\s+)*(?:declare|typeset|local)\b[^;&|\n]*\s-\w*n"#, "");
    lre!(re_placeholder_name, r"__INLINE_SHELL_VALUE__|__CMDSUB", "");
    lre!(re_placeholder_word, r"__INLINE_SHELL_VALUE__|__CMDSUB__", "");
    lre!(re_runs_text, r"\b(?:eval|trap|source)\b|(?:^|\s)\.\s", "");
    lre!(re_quotes_only, r#"'[^']*'|"(?:[^"\\]|\\.)*""#, "");
    lre!(re_plain_value, r"^[\w./@%+=:,-]*$", "");
    lre!(re_var_text, r"^\$\{?([A-Za-z_]\w*)\}?$", "");
    let mut local;
    let pe: &mut Vec<Entry> = if share {
        s
    } else {
        local = s.clone();
        &mut local
    };
    let u = readonly::le(e);
    let zt = re_dup().replace_all(&re_quoted().replace_all(e, ""), ">");
    let zb = re_bg_set().is_match(&zt);
    let te = wxn(e, u.len());
    let mut group_bg = false;
    let le: i64 = match &te {
        None => {
            if re_andor().is_match(&zt) && !perm_flow::k0e(e) {
                i64::MIN
            } else {
                i64::MAX
            }
        }
        Some(t) => t.iter().find(|st| st.ty == "&&" || st.ty == "||").map_or(i64::MAX, |st| st.after).max(t.iter().find(|st| st.ty != "&&").map_or(i64::MAX, |st| st.after)),
    };
    let after = |st: i64, group_bg: bool| y || zb || group_bg || st > le;
    let ze = |pe: &mut Vec<Entry>, st: &str| {
        let changes_dir = s4(st, true).iter().chain(s4(st, false).iter()).any(|kt| kt.iter().enumerate().any(|(lt, bt)| (bt.starts_with('$') || re_cd_word().is_match(&sp(bt))) && kt[..lt].iter().all(|jt| wrapper(&sp(jt)) || jt.starts_with('-'))))
            || (re_cd_any().is_match(st) && re_dynamic().is_match(st));
        if changes_dir {
            pe.push(unknown_cd());
        }
        let names = if re_sets_any().is_match(st) || re_sets_any_unquoted().is_match(&re_q().replace_all(st, "")) {
            vec![ANY_NAME.to_string()]
        } else {
            let mut v: Vec<String> = Vec::new();
            let blanked = re_var().replace_all(st, " ");
            for (a, b) in re_name().find_all(&blanked) {
                let n = blanked[a..b].to_string();
                if !v.contains(&n) {
                    v.push(n);
                }
            }
            v
        };
        pe.push(Entry { text: st.to_string(), cd: false, names, exports: false, unread: true });
    };
    let ve = te.is_none() && re_pipe_bg().is_match(&re_andor().replace_all(&zt, ""));
    let mut qe: HashSet<i64> = HashSet::new();
    for sep in te.iter().flatten() {
        if sep.ty == "|" || sep.ty == "|&" {
            qe.insert(sep.after);
            qe.insert(sep.after + 1);
        } else if sep.ty == "&" {
            qe.insert(sep.after);
        }
    }
    let mut je = 0usize;
    let mut tt: HashSet<usize> = HashSet::new();
    let command = current().budget.borrow().command.clone();
    for (st, kt) in u.iter().enumerate() {
        let st = st as i64;
        let bt = kt.trim();
        let lt = after(st, group_bg);
        let jt = !ve && !qe.contains(&st);
        let rn = bt.starts_with('{') && re_group_tail().is_match(bt);
        if rn || (bt.starts_with('(') && bt.ends_with(')')) {
            let xo = re_group_end().replace_all(&bt[1..], "");
            if r >= MAX_GROUP_DEPTH {
                if (wj(&xo) || kxn(&xo)) && j0e(&[command.as_str(), bt]) {
                    return Some(w0e(false, false));
                }
                ze(pe, bt);
                continue;
            }
            if let Some(fo) = wht(env, input, &xo, a, pe, &[], h, lt, r + 1, rn && jt) {
                return Some(fo);
            }
            if rn {
                ze(pe, bt);
                let uo = re_quoted().replace_all(&xo, "");
                group_bg = group_bg || (re_andor().is_match(&uo) && !perm_flow::k0e(&xo)) || re_bg().is_match(&re_bg_strip().replace_all(&uo, ""));
            }
            continue;
        }
        let xt: Vec<String> = s4(bt, true).into_iter().flatten().collect();
        let en = xt.iter().any(|xo| shell(&avt(xo)));
        if !en && !re_sets_start().is_match(bt) {
            ze(pe, bt);
            continue;
        }
        let analyze::Parsed::Tree(hn) = analyze::parse_command(bt) else {
            if en && xt.iter().any(|xo| c_flag(xo)) && wj(bt) && j0e(&[command.as_str(), bt]) {
                return Some(w0e(false, false));
            }
            ze(pe, bt);
            continue;
        };
        if bt.is_empty() {
            ze(pe, bt);
            continue;
        }
        let value_of = |pe: &Vec<Entry>, xo: Option<&str>, ut: &mut bool| -> String {
            let fo: Vec<&Entry> = pe.iter().filter(|co| xo.is_some_and(|x| co.names.iter().any(|n| n == x || n == ANY_NAME))).collect();
            *ut = *ut || (lt && !fo.is_empty());
            let Some(xo) = xo else { return FI.to_string() };
            let assign = super::jsre::uncached(&format!(r#"(?:^|\s){xo}(\+?)=(?:"([^"$`\\]*)"|'([^']*)'|([^\s"'$`\\]*))(?:\s|$)"#), "");
            let assigns = super::jsre::uncached(&format!(r"(?:^|\s){xo}\+?="), "");
            let mut uo = String::new();
            for co in fo.iter().rev() {
                if co.unread {
                    return FI.to_string();
                }
                if co.text == "unset" || co.text.starts_with("unset ") || co.text.starts_with("unset\t") || co.text.starts_with("unset\n") {
                    return uo;
                }
                if let Some(bo) = assign.captures(&co.text) {
                    let yo = format!("{}{uo}", bo.get(2).or_else(|| bo.get(3)).or_else(|| bo.get(4)).map_or("", |m| m.as_str()));
                    if !re_plain_value().is_match(&yo) {
                        return FI.to_string();
                    }
                    if bo.get(1).map_or("", |m| m.as_str()) != "+" {
                        return yo;
                    }
                    uo = yo;
                    continue;
                }
                if assigns.is_match(&co.text) {
                    return FI.to_string();
                }
            }
            if uo.is_empty() { FI.to_string() } else { uo }
        };
        let mut spans: Vec<(usize, usize, String)> = Vec::new();
        let mut ut = false;
        fn walk(n: &N, pe: &Vec<Entry>, spans: &mut Vec<(usize, usize, String)>, ut: &mut bool, value_of: &dyn Fn(&Vec<Entry>, Option<&str>, &mut bool) -> String) {
            if matches!(n.ty.as_str(), "simple_expansion" | "expansion" | "arithmetic_expansion") {
                let name = re_var_text().captures(&n.text).and_then(|c| c.get(1).map(|m| m.as_str().to_string()));
                let v = value_of(pe, name.as_deref(), ut);
                spans.push((n.start, n.end, v));
            } else if matches!(n.ty.as_str(), "command_substitution" | "process_substitution") {
                spans.push((n.start, n.end, "__CMDSUB__".into()));
            } else {
                *ut = *ut || n.ty == "ansi_c_string";
                for c in &n.children {
                    walk(c, pe, spans, ut, value_of);
                }
            }
        }
        walk(&hn, pe, &mut spans, &mut ut, &value_of);
        let mut en_bytes: Vec<u8> = bt.as_bytes().to_vec();
        for (xo, fo, uo) in spans.iter().rev() {
            let (xo, fo) = ((*xo).min(en_bytes.len()), (*fo).min(en_bytes.len()));
            if xo <= fo {
                en_bytes.splice(xo..fo, uo.bytes());
            }
        }
        let en_text = String::from_utf8_lossy(&en_bytes).into_owned();
        let mn = analyze::analyze_with(&en_text, &Opts { reads_divergent_shapes: h, ..Default::default() });
        let mn = match mn {
            Outcome::Simple(m) if !ut => m,
            _ => {
                if en && xt.iter().any(|xo| c_flag(xo)) && ((wj(&re_esc_ntr().replace_all(bt, "\n")) && j0e(&[command.as_str(), bt, en_text.as_str()])) || perm_flow::escape_codes(bt)) {
                    return Some(w0e(false, false));
                }
                ze(pe, bt);
                continue;
            }
        };
        if re_nameref().is_match(bt) {
            ze(pe, bt);
            continue;
        }
        let gn = njr(bt, &mn.commands);
        if gn.as_ref().is_some_and(|gn| gn.names.iter().any(|xo| re_placeholder_name().is_match(xo))) {
            ze(pe, bt);
            continue;
        }
        if let Some(gn) = gn {
            if jt {
                pe.push(gn);
            } else {
                ze(pe, bt);
            }
            continue;
        }
        for xo in &mn.commands {
            let fo = g.iter().enumerate().position(|(yo, bo)| yo >= je && bo.argv.len() == xo.argv.len() && xo.argv.iter().enumerate().all(|(oo, ko)| *ko == bo.argv[oo] || re_placeholder_word().is_match(ko)));
            if let Some(fo) = fo {
                je = fo + 1;
                tt.insert(fo);
            }
            let unread = pe.iter().any(|ko| ko.unread);
            let cmd = match fo.map(|f| &g[f]) {
                None => xo.clone(),
                Some(uo) => Cmd {
                    argv: uo.argv.iter().enumerate().map(|(yo, bo)| if xo.argv[yo].contains("__CMDSUB__") || (xo.argv[yo].contains(FI) && unread) { xo.argv[yo].clone() } else { bo.clone() }).collect(),
                    ..uo.clone()
                },
            };
            if let Some(co) = dollar_an(env, input, a, &cmd, pe, lt) {
                return Some(co);
            }
        }
        let kept = if re_runs_text().is_match(bt) { bt.to_string() } else { re_quotes_only().replace_all(bt, "''") };
        ze(pe, &kept);
    }
    let zz = after(u.len() as i64, group_bg);
    for (st, kt) in g.iter().enumerate() {
        if tt.contains(&st) {
            continue;
        }
        if let Some(bt) = dollar_an(env, input, a, kt, pe, zz) {
            return Some(bt);
        }
    }
    None
}

pub(super) fn cd_entries(texts: &[String]) -> Vec<Entry> {
    texts.iter().flat_map(|cn| readonly::le(cn)).map(|cn| cn.trim().to_string()).filter(|cn| perm_flow::cd_command(cn)).map(Entry::cd).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(e: &[&str]) -> Vec<String> {
        e.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_positional_argument_is_written_into_the_script_and_a_missing_one_is_guarded() {
        let t = tjr(&words(&["sh", "-c", "rm -rf \"$1/\"", "sh", "build"]), "/home/u").unwrap();
        assert_eq!(t.judged.as_deref(), Some("rm -rf \"build/\""));
        let t = tjr(&words(&["bash", "-c", "rm -rf \"${1:?}/\""]), "/home/u").unwrap();
        assert_eq!(t.judged.as_deref(), Some(format!("rm -rf \"{GUARDED}/\"").as_str()));
        let t = tjr(&words(&["sh", "-c", "rm -rf \"$1/\"", "sh", "$(pwd)"]), "/home/u").unwrap();
        assert_eq!(t.judged.as_deref(), Some(format!("rm -rf \"{FI}/\"").as_str()));
        assert!(tjr(&words(&["python3", "-c", "rm"]), "/home/u").is_none());
        assert!(tjr(&words(&["sh", "script.sh"]), "/home/u").is_none());
    }

    #[test]
    fn a_value_built_target_in_a_script_gets_the_guard_guidance() {
        let mut p = Perm::new(B::Ask, format!("Dangerous rm operation detected: '${{{FI}}}/'"));
        p.reason = Some(Reason::Safety { reason: "Dangerous rm operation on root".into(), approvable: false, breaker: Some("dangerousRemoval".into()), also: vec![], removal_rule: None });
        let out = rjr(p);
        assert!(out.message.ends_with("Pass a literal path, or guard the value with ${NAME:?}."), "{}", out.message);
        assert!(matches!(&out.reason, Some(Reason::Safety { reason, .. }) if reason == "Dangerous rm operation in a shell -c script, on a target built from a value known only when it runs"));
        let mut plain = Perm::new(B::Ask, "Dangerous rm operation detected: '/'");
        plain.reason = Some(Reason::Safety { reason: "Dangerous rm operation on root".into(), approvable: false, breaker: Some("dangerousRemoval".into()), also: vec![], removal_rule: None });
        assert_eq!(rjr(plain.clone()), plain);
    }

    #[test]
    fn separators_are_counted_between_statements() {
        let seps = wxn("cd /tmp && rm -rf x; echo y", 3).unwrap();
        let kinds: Vec<(i64, &str)> = seps.iter().map(|s| (s.after, s.ty.as_str())).collect();
        assert_eq!(kinds, vec![(0, "&&"), (1, ";")]);
        assert!(wxn("cd /tmp && rm -rf x", 3).is_none());
    }
}
