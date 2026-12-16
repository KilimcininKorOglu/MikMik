use serde_json::Value;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Default,
    AcceptEdits,
    Plan,
    Other,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Safety {
    pub message: String,
    pub approvable: bool,
    pub breaker: Option<&'static str>,
    pub also: Vec<&'static str>,
}

/// What a Bash ask rule's ask says when nobody can answer it (2.1.346
/// linux-x64: "Claude requested permissions to use " 102602159 + ", but you
/// haven't granted it yet." 102601905).
pub const BASH_ASK_RULE: &str = "Claude requested permissions to use Bash, but you haven't granted it yet.";

/// A scoped Bash deny or ask rule as the check applies it to each part of a
/// command: the rule's content, the code naming its source, and whether the
/// session added it (a session's exact ask rule does not answer ahead of
/// a prefix deny rule; one from settings does).
#[derive(Clone, Debug)]
pub struct PartRule {
    pub content: String,
    pub code: &'static str,
    pub session: bool,
}

impl AsRef<str> for PartRule {
    fn as_ref(&self) -> &str {
        &self.content
    }
}

pub struct Env<'a> {
    pub cwd: String,
    pub roots: Vec<String>,
    pub home: String,
    pub mode: Mode,
    pub offer_accept_edits: bool,
    pub guard: &'a dyn Fn(&str) -> Option<Safety>,
    pub allow_rules: Vec<String>,
    /// Scoped Bash deny and ask rules: each part they name is refused or
    /// asked about ahead of its path checks.
    pub deny_rules: Vec<PartRule>,
    pub ask_rules: Vec<PartRule>,
    pub read_dirs: Vec<String>,
    pub reads_checked: bool,
    pub denied: &'a dyn Fn(&str, &'static str) -> Option<&'static str>,
    pub carried_out: &'a dyn Fn(&str) -> Option<String>,
    /// Files the write check allows ahead of its safety checks (agent memory,
    /// the preview launch config): any mode writes them once no deny rule
    /// matches.
    pub internal: &'a dyn Fn(&str) -> bool,
}

fn no_deny(_: &str, _: &'static str) -> Option<&'static str> {
    None
}

impl<'a> Env<'a> {
    pub fn with_cwd(&self, cwd: &str) -> Env<'a> {
        Env {
            cwd: cwd.to_string(),
            roots: self.roots.clone(),
            home: self.home.clone(),
            mode: self.mode,
            offer_accept_edits: self.offer_accept_edits,
            guard: self.guard,
            allow_rules: self.allow_rules.clone(),
            deny_rules: self.deny_rules.clone(),
            ask_rules: self.ask_rules.clone(),
            read_dirs: self.read_dirs.clone(),
            reads_checked: self.reads_checked,
            denied: self.denied,
            carried_out: self.carried_out,
            internal: self.internal,
        }
    }

    pub fn without_denies(&self) -> Env<'a> {
        Env { denied: &no_deny, ..self.with_cwd(&self.cwd) }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum B {
    Allow,
    Ask,
    Deny,
    Pass,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Reason {
    Other { reason: String, miss: Option<&'static str> },
    Safety { reason: String, approvable: bool, breaker: Option<String>, also: Vec<String>, removal_rule: Option<&'static str> },
    WorkingDir { reason: String },
    Sub { reasons: Vec<(String, Perm)>, on_wire_safety: bool },
    Mode { mode: &'static str },
    Rule { code: &'static str },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Perm {
    pub b: B,
    pub message: String,
    pub reason: Option<Reason>,
    pub suggestions: Option<Vec<Value>>,
    pub blocked_path: Option<String>,
    pub overridable: bool,
}

impl Perm {
    pub fn new(b: B, message: impl Into<String>) -> Perm {
        Perm { b, message: message.into(), reason: None, suggestions: None, blocked_path: None, overridable: false }
    }
    pub fn pass(message: &str) -> Perm {
        Perm::new(B::Pass, message)
    }
    pub fn ask_other(message: impl Into<String>, reason: impl Into<String>, miss: &'static str) -> Perm {
        let mut p = Perm::new(B::Ask, message);
        p.reason = Some(Reason::Other { reason: reason.into(), miss: Some(miss) });
        p
    }
    pub fn ask_reason(reason: impl Into<String>, miss: &'static str) -> Perm {
        let r: String = reason.into();
        Perm::ask_other(r.clone(), r, miss)
    }
    pub fn allow_reason(reason: &str) -> Perm {
        let mut p = Perm::new(B::Allow, "");
        p.reason = Some(Reason::Other { reason: reason.into(), miss: None });
        p
    }
    pub fn with_suggestions(mut self, s: Vec<Value>) -> Perm {
        self.suggestions = Some(s);
        self
    }
    pub fn safety(&self) -> Option<&Reason> {
        match &self.reason {
            Some(r @ Reason::Safety { .. }) => Some(r),
            _ => None,
        }
    }
}

pub fn bypass_immune(b: &str) -> bool {
    matches!(
        b,
        "dangerousRemoval" | "removalCheckedWhenRun" | "isolatePeerMachines" | "restrictedMode" | "outsideReadsBlocked" | "connectorFileSend" | "claudeChatsRead" | "memoryAfterChatsRead" | "unfinishedCheck"
    )
}

pub fn classifier_routed(b: &str) -> bool {
    matches!(b, "dangerousRemoval" | "removalCheckedWhenRun" | "backgroundOperator" | "suspiciousWindowsPath")
}

fn breakers(r: &Reason) -> Vec<String> {
    match r {
        Reason::Safety { breaker, also, .. } => breaker.iter().cloned().chain(also.iter().cloned()).collect(),
        _ => vec![],
    }
}

pub fn p3(r: &Reason) -> bool {
    breakers(r).iter().any(|b| bypass_immune(b))
}

pub fn rw(r: &Reason) -> bool {
    matches!(r, Reason::Safety { breaker: Some(b), .. } if classifier_routed(b))
}

pub fn jl(r: &Option<Reason>) -> bool {
    matches!(r, Some(Reason::Safety { breaker: Some(b), .. }) if b == "outsideReadsBlocked")
}

pub fn mj(p: &Perm) -> bool {
    p.b == B::Ask && matches!(&p.reason, Some(r @ Reason::Safety { .. }) if p3(r) && !rw(r))
}

pub fn wi<'a>(r: &'a Option<Reason>, pred: &dyn Fn(&Reason) -> bool) -> Option<&'a Reason> {
    match r {
        Some(s @ Reason::Safety { .. }) => pred(s).then_some(s),
        Some(Reason::Sub { reasons, .. }) => reasons.iter().find_map(|(_, p)| wi(&p.reason, pred)),
        _ => None,
    }
}

pub fn fx(e: Perm, o: Option<&Perm>) -> Perm {
    let (Some(Reason::Safety { breaker: eb, also: ealso, .. }), Some(Reason::Safety { breaker: ob, also: oalso, .. })) = (e.reason.as_ref(), o.and_then(|o| o.reason.as_ref())) else {
        return e;
    };
    let mut h: Vec<String> = Vec::new();
    for x in ealso.iter().cloned().chain(ob.iter().cloned()).chain(oalso.iter().cloned()) {
        if !h.contains(&x) {
            h.push(x);
        }
    }
    h.retain(|x| Some(x) != eb.as_ref());
    if h.is_empty() {
        return e;
    }
    let mut out = e.clone();
    if let Some(Reason::Safety { also, .. }) = out.reason.as_mut() {
        *also = h;
    }
    out
}

pub fn ew(_p: &Perm) -> bool {
    false
}

pub fn jt(p: &Perm) -> bool {
    if p.b != B::Ask || ew(p) {
        return false;
    }
    match &p.reason {
        None | Some(Reason::Other { .. }) => true,
        Some(Reason::Sub { reasons, .. }) => reasons.iter().all(|(_, s)| matches!(s.b, B::Allow | B::Pass) || jt(s)),
        _ => false,
    }
}

pub fn aw(p: &Perm) -> u8 {
    match p.b {
        B::Allow => {
            if qnn(&p.reason) {
                0
            } else {
                1
            }
        }
        B::Pass => 2,
        B::Ask => {
            if jt(p) {
                3
            } else if ew(p) || wi(&p.reason, &|r| p3(r)).is_some() {
                5
            } else {
                4
            }
        }
        B::Deny => 6,
    }
}

pub fn ume(p: &Perm) -> u8 {
    if wi(&p.reason, &|r| p3(r) && !rw(r)).is_some() {
        return 2;
    }
    u8::from(wi(&p.reason, &|r| p3(r)).is_some())
}

pub fn qnn(r: &Option<Reason>) -> bool {
    match r {
        Some(Reason::Sub { reasons, .. }) => reasons.iter().all(|(_, p)| qnn(&p.reason)),
        _ => false,
    }
}

pub fn g4<'a>(results: impl IntoIterator<Item = &'a Perm>, skip_routed: bool) -> Option<&'a Perm> {
    results.into_iter().find(|p| p.b == B::Ask && wi(&p.reason, &|r| p3(r) && (!skip_routed || !rw(r))).is_some())
}

pub fn unique_labels(items: Vec<(String, Perm)>) -> Vec<(String, Perm)> {
    let mut out: Vec<(String, Perm)> = Vec::new();
    let mut counts: Vec<(String, usize)> = Vec::new();
    for (g, h) in items {
        let mut y = g.clone();
        let mut r = counts.iter().find(|(k, _)| *k == g).map(|(_, n)| *n).unwrap_or(2);
        while out.iter().any(|(k, _)| *k == y) {
            y = format!("{g} #{r}");
            r += 1;
        }
        if let Some(c) = counts.iter_mut().find(|(k, _)| *k == g) {
            c.1 = r;
        } else {
            counts.push((g, r));
        }
        out.push((y, h));
    }
    out
}

pub fn git_bash_to_win32(e: &str) -> String {
    if e.starts_with("//") {
        return e.replace('/', "\\");
    }
    let drive = |rest: &str| -> Option<(char, usize)> {
        let letter = rest.chars().next().filter(char::is_ascii_alphabetic)?;
        (rest.len() == 1 || rest[1..].starts_with('/')).then_some((letter.to_ascii_uppercase(), 1))
    };
    for prefix in ["/cygdrive/", "/"] {
        if let Some(rest) = e.strip_prefix(prefix) {
            if let Some((letter, len)) = drive(rest) {
                let tail = &rest[len..];
                return format!("{letter}:{}", if tail.is_empty() { "\\".to_string() } else { tail.replace('/', "\\") });
            }
        }
    }
    e.replace('/', "\\")
}

pub fn git_bash_drive_path(e: &str) -> std::borrow::Cow<'_, str> {
    let rest = e.strip_prefix("/cygdrive/").or_else(|| e.strip_prefix('/')).map(str::as_bytes);
    let shaped = matches!(rest, Some([letter, b'/', ..]) if letter.is_ascii_alphabetic());
    if cfg!(windows) && shaped { std::borrow::Cow::Owned(git_bash_to_win32(e)) } else { std::borrow::Cow::Borrowed(e) }
}

pub fn normalize(p: &str) -> String {
    let abs = p.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !abs {
                    out.push("..");
                }
            }
            s => out.push(s),
        }
    }
    let joined = out.join("/");
    if abs {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".to_string()
    } else {
        joined
    }
}

pub fn resolve(cwd: &str, p: &str) -> String {
    if cfg!(windows) {
        crate::node_path::resolve_from(cwd, p)
    } else if p.starts_with('/') {
        normalize(p)
    } else {
        normalize(&format!("{cwd}/{p}"))
    }
}

pub fn is_absolute(p: &str) -> bool {
    if cfg!(windows) { crate::platform::is_absolute(p) } else { p.starts_with('/') }
}

pub fn absolute(cwd: &str, p: &str) -> String {
    if is_absolute(p) { p.to_string() } else { resolve(cwd, p) }
}

pub fn host_dirname(p: &str) -> String {
    if cfg!(windows) { crate::node_path::dirname(p) } else { dirname(p) }
}

fn host_basename(p: &str) -> String {
    if cfg!(windows) { crate::node_path::basename(p) } else { basename(p) }
}

pub fn dirname(p: &str) -> String {
    match p.trim_end_matches('/').rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => p[..i].to_string(),
        None => ".".to_string(),
    }
}

pub fn basename(p: &str) -> String {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}

pub fn realpath(p: &str) -> (String, bool) {
    realpath_from(p, crate::platform::canonicalize(p).ok().map(|r| r.display().to_string()))
}

/// `realpath(p)` given what resolving `p` itself already gave.
fn realpath_from(p: &str, real: Option<String>) -> (String, bool) {
    if let Some(r) = real {
        return (r, true);
    }
    let mut rest: Vec<String> = Vec::new();
    let mut cur = p.to_string();
    loop {
        let name = host_basename(&cur);
        let parent = host_dirname(&cur);
        if parent == cur || name.is_empty() {
            return (p.to_string(), false);
        }
        rest.push(name);
        cur = parent;
        if let Ok(r) = crate::platform::canonicalize(&cur) {
            let separator = if cfg!(windows) { '\\' } else { '/' };
            let mut out = r.display().to_string();
            for seg in rest.iter().rev() {
                if !out.ends_with(separator) {
                    out.push(separator);
                }
                out.push_str(seg);
            }
            return (out, false);
        }
    }
}

pub fn real_if_exists(p: &str) -> String {
    crate::platform::canonicalize(p).map(|r| r.display().to_string()).unwrap_or_else(|_| p.to_string())
}

pub fn within(path: &str, dir: &str) -> bool {
    if cfg!(windows) {
        let fold = |p: &str| if is_absolute(p) { crate::node_path::normalize(p) } else { p.to_string() };
        let (p, d) = (fold(path), fold(dir));
        return d.trim_end_matches(['/', '\\']).is_empty() || crate::platform::path_cmp::is_within(&p, &d);
    }
    let (np, nd) = (if path.starts_with('/') { normalize(path) } else { path.to_string() }, if dir.starts_with('/') { normalize(dir) } else { dir.to_string() });
    let p = np.trim_end_matches('/');
    let d = nd.trim_end_matches('/');
    if d.is_empty() {
        return true;
    }
    #[cfg(target_os = "macos")]
    let (p, d) = (mac_alias(&p.to_lowercase()), mac_alias(&d.to_lowercase()));
    #[cfg(not(target_os = "macos"))]
    let (p, d) = (p.to_string(), d.to_string());
    p == d || p.starts_with(&format!("{d}/"))
}

#[cfg(target_os = "macos")]
fn mac_alias(p: &str) -> String {
    for d in ["etc", "var", "tmp", "home"] {
        if let Some(rest) = p.strip_prefix(&format!("/private/{d}")) {
            if rest.is_empty() || rest.starts_with('/') {
                return format!("/{d}{rest}");
            }
        }
    }
    p.to_string()
}

pub fn tilde(e: &str, home: &str) -> String {
    if cfg!(windows) && (e == "~" || e.starts_with("~/") || e.starts_with("~\\")) {
        format!("{home}{}", &e[1..])
    } else if e == "~" {
        home.to_string()
    } else if let Some(rest) = e.strip_prefix("~/") {
        format!("{}/{rest}", home.trim_end_matches('/'))
    } else {
        e.to_string()
    }
}

pub fn glob_index(e: &str) -> Option<usize> {
    e.char_indices().find_map(|(at, c)| match c {
        '*' | '?' => Some(at),
        '[' if e[at + 1..].contains(']') => Some(at),
        _ => None,
    })
}

pub fn dotdot_after_segment(e: &str) -> bool {
    let mut seen = false;
    for t in e.split(|c: char| c == '/' || (cfg!(windows) && c == '\\')) {
        if t.is_empty() || t == "." {
            continue;
        }
        if t == ".." {
            if seen {
                return true;
            }
        } else {
            seen = true;
        }
    }
    false
}

pub fn glob_before_dotdot(e: &str) -> bool {
    let n: Vec<&str> = e.split(['/', '\\']).collect();
    n.iter().enumerate().any(|(t, s)| {
        if *s != ".." {
            return false;
        }
        let i = n[..t].join("/");
        glob_index(&i).is_some() || (i.contains('[') && n[t + 1..].join("/").contains(']'))
    })
}

fn glob_before_dotdot_refusal(e: &str) -> PC {
    PC {
        allowed: false,
        resolved: e.to_string(),
        reason: Some(PR::Safety {
            reason: format!("A glob before the '..' in '{e}' is expanded by the shell before the path is opened, so the target cannot be checked against the read block (permissions.blockReadsOutsideWorkingDirectories) or the Read deny rules. Spell the path without the glob."),
            approvable: false,
            breaker: Some("outsideReadsBlocked".to_string()),
            also: vec![],
        }),
        in_wd: None,
    }
}

pub fn placeholder(e: &str) -> bool {
    super::analyze::has_placeholder(e)
}

fn root_spellings(env: &Env) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for r in &env.roots {
        let (real, _) = realpath(r);
        for s in [r.clone(), real] {
            if !out.contains(&s) {
                out.push(s);
            }
        }
    }
    out
}

pub fn in_working_dirs(env: &Env, spellings: &[String]) -> bool {
    let roots = root_spellings(env);
    spellings.iter().all(|s| roots.iter().any(|r| within(s, r)))
}

#[derive(Clone, Debug, PartialEq)]
pub enum PR {
    Other(String),
    Safety { reason: String, approvable: bool, breaker: Option<String>, also: Vec<String> },
    Rule { code: &'static str },
}

impl PR {
    pub fn to_reason(&self) -> Reason {
        match self {
            PR::Other(r) => Reason::Other { reason: r.clone(), miss: None },
            PR::Safety { reason, approvable, breaker, also } => Reason::Safety {
                reason: reason.clone(),
                approvable: *approvable,
                breaker: breaker.clone(),
                also: also.clone(),
                removal_rule: None,
            },
            PR::Rule { code } => Reason::Rule { code: *code },
        }
    }
    pub fn text(&self) -> &str {
        match self {
            PR::Other(r) => r,
            PR::Safety { reason, .. } => reason,
            PR::Rule { .. } => "",
        }
    }
}

impl PC {
    pub fn denied_by_rule(&self) -> bool {
        !self.allowed && matches!(self.reason, Some(PR::Rule { .. }))
    }
}

pub fn deny_rule_message(subject: &str, direction: &str, path: &str) -> String {
    format!("{subject} {direction} '{path}' was blocked by a deny rule.")
}

#[derive(Clone, Debug, PartialEq)]
pub struct PC {
    pub allowed: bool,
    pub resolved: String,
    pub reason: Option<PR>,
    pub in_wd: Option<bool>,
}

fn pc_other(path: &str, reason: &str) -> PC {
    PC { allowed: false, resolved: path.to_string(), reason: Some(PR::Other(reason.to_string())), in_wd: None }
}

fn s_check(env: &Env, raw: &str, resolved: &str, op: &str) -> PC {
    let mut spellings = vec![resolved.to_string()];
    if raw != resolved {
        spellings.push(raw.to_string());
    }
    let kind = if op == "read" { "read" } else { "edit" };
    if let Some(code) = spellings.iter().find_map(|spelling| (env.denied)(spelling, kind)) {
        return PC { allowed: false, resolved: resolved.to_string(), reason: Some(PR::Rule { code }), in_wd: None };
    }
    // 2.1.346 allows agent memory and the preview launch config for writing
    // after the deny rules and before the safety checks, in every mode
    // (darwin-arm64 82239566 "Agent memory files are allowed for writing",
    // 82237172 "Preview launch config is allowed for writing").
    if op != "read" && (env.internal)(raw) {
        return PC { allowed: true, resolved: resolved.to_string(), reason: None, in_wd: Some(in_working_dirs(env, &spellings)) };
    }
    if op != "read" {
        if let Some(sf) = (env.guard)(resolved).or_else(|| if raw != resolved { (env.guard)(raw) } else { None }) {
            return PC {
                allowed: false,
                resolved: resolved.to_string(),
                reason: Some(PR::Safety {
                    reason: sf.message,
                    approvable: sf.approvable,
                    breaker: sf.breaker.map(str::to_string),
                    also: sf.also.iter().map(|s| s.to_string()).collect(),
                }),
                in_wd: None,
            };
        }
    }
    let d = in_working_dirs(env, &spellings);
    if op == "read" && !d && spellings.iter().all(|sp| env.read_dirs.iter().any(|r| within(sp, r))) {
        return PC { allowed: true, resolved: resolved.to_string(), reason: None, in_wd: Some(false) };
    }
    if d && (op == "read" || env.mode == Mode::AcceptEdits) {
        return PC { allowed: true, resolved: resolved.to_string(), reason: None, in_wd: Some(true) };
    }
    if op != "read" {
        if let Some(sentence) = (env.carried_out)(raw) {
            return PC {
                allowed: false,
                resolved: resolved.to_string(),
                reason: Some(PR::Safety { reason: sentence, approvable: false, breaker: None, also: vec![] }),
                in_wd: Some(d),
            };
        }
    }
    PC { allowed: false, resolved: resolved.to_string(), reason: None, in_wd: Some(d) }
}

pub(crate) fn chi(env: &Env, abs: &str, op: &str) -> PC {
    // `abs` is resolved once for both its landing and the checked target.
    let real = crate::platform::canonicalize(abs).ok().map(|r| r.display().to_string());
    let landing = real.clone().unwrap_or_else(|| abs.to_string());
    let mut c = s_check(env, abs, &realpath_from(abs, real).0, op);
    c.resolved = if op == "read" || c.allowed { landing } else { abs.to_string() };
    c
}

fn glob_read(env: &Env, e: &str, cwd: &str, op: &str) -> PC {
    let prefix = match glob_index(e) {
        None => e.to_string(),
        Some(n) => match if cfg!(windows) { e[..n].rfind(['/', '\\']) } else { e[..n].rfind('/') } {
            None => ".".to_string(),
            Some(t) => {
                let s = &e[..t];
                if s.is_empty() { "/".to_string() } else { s.to_string() }
            }
        },
    };
    let (u, mut l) = if cfg!(windows) {
        (absolute(cwd, &prefix), absolute(cwd, e))
    } else {
        (if prefix.starts_with('/') { prefix.clone() } else { format!("{cwd}/{prefix}") }, if e.starts_with('/') { e.to_string() } else { format!("{cwd}/{e}") })
    };
    loop {
        let (a, canonical) = realpath(&l);
        let r = host_dirname(&l);
        if canonical || l == u || r == l {
            let mut c = s_check(env, &l, &a, op);
            c.resolved = if canonical { a } else { l.clone() };
            return c;
        }
        l = r;
    }
}

fn dotdot_walk(env: &Env, e: &str, cwd: &str, op: &str) -> Option<PC> {
    let o = if e.starts_with('/') { e.to_string() } else { format!("{cwd}/{e}") };
    let mut u = "/".to_string();
    let mut l: Vec<&str> = Vec::new();
    for c in o.split('/') {
        if c.is_empty() || c == "." {
            continue;
        }
        if c != ".." {
            l.push(c);
            continue;
        }
        if !l.is_empty() {
            let joined = format!("{}/{}", u.trim_end_matches('/'), l.join("/"));
            let (real, canonical) = realpath(&joined);
            if !canonical {
                return None;
            }
            u = real;
            l.clear();
        }
        u = dirname(&u);
    }
    let a = if l.is_empty() { u.clone() } else { format!("{}/{}", u.trim_end_matches('/'), l.join("/")) };
    let (resolved, _) = realpath(&a);
    let c = s_check(env, &a, &resolved, op);
    if c.allowed || (c.in_wd == Some(true) && c.reason.is_none()) {
        return None;
    }
    let mut c = c;
    c.resolved = if op == "read" { real_if_exists(&a) } else { a };
    let _ = resolved;
    Some(c)
}

pub const BRACE_REASON: &str = "Brace characters in write target require manual approval \u{2014} bash may brace-expand to paths outside the working directory";
pub const GLOB_REASON: &str = "Glob patterns are not allowed in write operations. Please specify an exact file path.";

pub fn fk(env: &Env, e: &str, cwd: &str, op: &str) -> PC {
    let o = tilde(e, &env.home);
    if o.starts_with('~') {
        return pc_other(&o, "Tilde expansion variants (~user, ~+, ~-) in paths require manual approval");
    }
    // On Windows `%VAR%` expands too.
    if o.contains('$') || (cfg!(windows) && o.contains('%')) || o.contains('`') || o.starts_with('=') {
        return pc_other(&o, "Shell expansion syntax in paths requires manual approval");
    }
    let o = git_bash_drive_path(&o).into_owned();
    if dotdot_after_segment(&o) {
        let walked = if cfg!(windows) { None } else { dotdot_walk(env, &o, cwd, op) };
        if !cfg!(windows) && op == "read" && !walked.as_ref().is_some_and(PC::denied_by_rule) && env.reads_checked && glob_before_dotdot(&o) {
            return glob_before_dotdot_refusal(&o);
        }
        return walked.unwrap_or_else(|| {
            pc_other(&o, "Path contains '..' traversal after a directory segment, which may follow a symlink outside the working directory")
        });
    }
    let write = op == "write" || op == "create";
    if write && o.contains(['{', '}']) {
        return pc_other(&o, BRACE_REASON);
    }
    if glob_index(&o).is_some() {
        if write {
            return pc_other(&o, GLOB_REASON);
        }
        return glob_read(env, &o, cwd, op);
    }
    let u = absolute(cwd, &o);
    chi(env, &u, op)
}

pub fn dirs_list(env: &Env) -> String {
    env.roots.iter().map(|t| format!("'{t}'")).collect::<Vec<_>>().join(", ")
}

pub fn inside_message(what: &str, dirs: &str) -> String {
    format!("{what} needs approval. The path is inside the working directories for this session ({dirs}), and Claude Code asks before a shell command creates, changes or removes files there.")
}

pub fn outside_message(what: &str, dirs: &str) -> String {
    format!("{what} needs approval. The path is outside the working directories for this session ({dirs}). Allowing runs the command as written.")
}

pub fn dir_for(env: &Env, path: &str) -> String {
    super::suggest::directory_of(&resolve(&env.cwd, path))
}

pub fn is_dir(p: &str) -> bool {
    Path::new(p).is_dir()
}
