use std::path::{Path, PathBuf};

use crate::bash_ast::jsre::lre;

#[derive(Clone, Debug, PartialEq)]
pub struct Resolved {
    pub lexical: String,
    pub canonical: Option<String>,
    pub skipped: bool,
    pub surfaced: Option<String>,
}

impl Resolved {
    fn refused(lexical: String, surfaced: Option<String>) -> Resolved {
        Resolved { lexical, canonical: None, skipped: false, surfaced }
    }

    pub fn unresolved(&self) -> bool {
        self.canonical.is_none() && !self.skipped
    }
}

pub const SEP: char = if cfg!(windows) { '\\' } else { '/' };

pub fn base_name(p: &str) -> String {
    if cfg!(windows) {
        return crate::node_path::basename(p);
    }
    let t = p.trim_end_matches('/');
    t.rsplit('/').next().unwrap_or("").to_string()
}

pub fn dir_name(p: &str) -> String {
    if cfg!(windows) {
        return crate::node_path::dirname(p);
    }
    if p.is_empty() {
        return ".".into();
    }
    let t = p.trim_end_matches('/');
    if t.is_empty() {
        return "/".into();
    }
    match t.rfind('/') {
        None => ".".into(),
        Some(i) => {
            let head = t[..i].trim_end_matches('/');
            if head.is_empty() { "/".into() } else { head.to_string() }
        }
    }
}

pub fn is_absolute(p: &str) -> bool {
    if cfg!(windows) { crate::platform::is_absolute(p) } else { p.starts_with('/') }
}

pub fn normalize(p: &str) -> String {
    if cfg!(windows) {
        return crate::node_path::normalize(p);
    }
    if p.is_empty() {
        return ".".into();
    }
    let absolute = p.starts_with('/');
    let trailing = p.ends_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !absolute {
                    out.push("..");
                }
            }
            other => out.push(other),
        }
    }
    let mut joined = out.join("/");
    if joined.is_empty() && !absolute {
        joined = ".".into();
    }
    if !joined.is_empty() && trailing {
        joined.push('/');
    }
    if absolute { format!("/{joined}") } else { joined }
}

pub fn resolve(base: &str, p: &str) -> String {
    if cfg!(windows) {
        return crate::node_path::resolve_from(base, p);
    }
    let joined = if is_absolute(p) { p.to_string() } else { format!("{base}/{p}") };
    let n = normalize(&joined);
    if n.len() > 1 { n.trim_end_matches('/').to_string() } else { n }
}

fn join(base: &str, name: &str) -> String {
    if cfg!(windows) { crate::node_path::join(base, name) } else { format!("{}/{name}", base.trim_end_matches('/')) }
}

pub fn nfc(s: &str) -> String {
    crate::unicode_norm::nfc(s)
}

lre!(pub(super) dot_segment_re, r"(^|[\\/])\.{1,2}[. ]*([\\/]|$)");
pub fn dot_segment(e: &str) -> bool {
    crate::bash_ast::jsre::checked(|| dot_segment_re().is_match(e)).unwrap_or(true)
}

fn fold(e: &str) -> String {
    e.chars().filter(|c| !matches!(*c as u32, 0x200c..=0x200f | 0x202a..=0x202e | 0x206a..=0x206f | 0xfeff)).collect::<String>().to_uppercase().to_lowercase()
}

fn automount_shape(e: &[String], f: &dyn Fn(&str) -> String) -> bool {
    (e.len() == 2 && f(&e[0]) == "net") || (e.len() == 3 && f(&e[0]) == "network" && f(&e[1]) == "servers")
}

fn automount_path(e: &str) -> Option<String> {
    if !e.starts_with('/') {
        return None;
    }
    let (mut n, mut t): (Vec<String>, Vec<String>) = (vec![], vec![]);
    for r in e.split('/') {
        if r.is_empty() || r == "." {
            continue;
        }
        if r == ".." {
            n.pop();
            t.pop();
            continue;
        }
        n.push(r.to_string());
        t.push(if n.len() <= 2 { fold(r) } else { r.to_string() });
        if automount_shape(&t, &|s| s.to_string()) {
            return Some(format!("/{}", n.join("/")));
        }
    }
    None
}

pub fn automount(e: &str) -> bool {
    automount_path(e).is_some()
}

lre!(pub(super) wsl_re, r"^[\\/]{2}wsl(?:\$|\.localhost)[\\/]([^\\/]*)", "i");
lre!(pub(super) wsl_empty_re, r"^\.{0,2}[. ]*$");
fn wsl(e: &str) -> bool {
    wsl_re().captures(e).is_some_and(|c| !wsl_empty_re().is_match(c.get(1).map_or("", |m| m.as_str())))
}

lre!(pub(super) nt_prefix_re, r"^[\\/]\?\?[\\/]");
fn nt_prefix(e: &str) -> bool {
    nt_prefix_re().is_match(e) || (e.contains("??") && nt_prefix_re().is_match(&win32_normalize(e)))
}

pub fn unc_shape(e: &str) -> bool {
    e.starts_with("//") || e.starts_with("\\\\") || e.starts_with("/\\") || e.starts_with("\\/")
        || crate::bash_ast::jsre::checked(|| nt_prefix(e)).unwrap_or(true)
}

fn win32_normalize(e: &str) -> String {
    let unified = e.replace('/', "\\");
    let mut out: Vec<&str> = Vec::new();
    for part in unified.split('\\') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    let lead = if unified.starts_with('\\') { "\\" } else { "" };
    format!("{lead}{}", out.join("\\"))
}

pub fn network_share(e: &str) -> bool {
    crate::bash_ast::jsre::checked(|| unc_shape(e) && !wsl(e)).unwrap_or(true)
}

lre!(pub(super) vol_re, r"\/\.(?:vol|file|nofollow|resolve)(?:\/|$)", "i");
lre!(pub(super) vol_head_re, r"^\.(?:vol|file|nofollow|resolve)$", "i");
pub fn volfs(e: &str) -> bool {
    crate::bash_ast::jsre::checked(|| volfs_inner(e)).unwrap_or(true)
}

fn volfs_inner(e: &str) -> bool {
    if !vol_re().is_match(e) || !e.starts_with('/') {
        return false;
    }
    let mut n: Vec<&str> = Vec::new();
    for t in e.split('/') {
        if t.is_empty() || t == "." {
            continue;
        }
        if t == ".." {
            n.pop();
            continue;
        }
        n.push(t);
        if n.len() == 1 && vol_head_re().is_match(t) {
            return true;
        }
    }
    false
}

const DATA_ALIASED: [&str; 16] = [
    "usr/local", "usr/libexec/cups", "usr/share/snmp", "AppleInternal", "Applications", "Library", "Users", "Volumes", "cores", "home", "media", "mnt", "opt", "pkg", "private", "sw",
];

fn lower2(e: &str) -> String {
    e.to_uppercase().to_lowercase()
}

fn strip_data_volume(e: &str) -> String {
    let n: Vec<&str> = e.split('/').collect();
    if n.len() < 5 || !n[0].is_empty() || lower2(n[1]) != "system" || lower2(n[2]) != "volumes" || lower2(n[3]) != "data" {
        return e.to_string();
    }
    let t = &n[4..];
    for r in DATA_ALIASED {
        let o: Vec<&str> = r.split('/').collect();
        if t.len() < o.len() {
            continue;
        }
        if o.iter().enumerate().all(|(i, part)| lower2(t[i]) == lower2(part)) {
            return format!("/{}", t.join("/"));
        }
    }
    e.to_string()
}

fn automount_spelling(e: &str) -> String {
    let t: Vec<&str> = e.split('/').collect();
    if t[0] != "" {
        return e.to_string();
    }
    let owned = |s: &[&str]| s.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let (prefix, at) = if automount_shape(&owned(&t[1..t.len().min(3)]), &fold) {
        ("/net/", 2)
    } else if t.len() >= 4 && automount_shape(&owned(&t[1..4]), &fold) {
        ("/Network/Servers/", 3)
    } else {
        return e.to_string();
    };
    let Some(host) = t.get(at).filter(|h| !h.is_empty()) else { return e.to_string() };
    let rest = &t[at + 1..];
    let host = host.chars().map(|c| c.to_ascii_lowercase()).collect::<String>();
    let host = host.strip_suffix('.').unwrap_or(&host).to_string();
    format!("{prefix}{host}{}", if rest.is_empty() { String::new() } else { format!("/{}", rest.join("/")) })
}

fn collapse_slashes(e: &str) -> String {
    let mut out = String::with_capacity(e.len());
    let mut last = false;
    for c in e.chars() {
        if c == '/' && last {
            continue;
        }
        last = c == '/';
        out.push(c);
    }
    out
}

fn real_path(p: &str) -> Result<Option<String>, ()> {
    let mut at = p.to_string();
    let mut rest: Vec<String> = Vec::new();
    let join = |head: &str, rest: &[String]| -> String {
        if rest.is_empty() { head.to_string() } else { format!("{}{SEP}{}", head.trim_end_matches(SEP), rest.join(&SEP.to_string())) }
    };
    while at != dir_name(&at) {
        match std::fs::read_link(&at) {
            Ok(_) => {
                return match crate::platform::canonicalize(&at) {
                    Ok(real) => Ok(Some(join(&real.to_string_lossy(), &rest))),
                    Err(_) => {
                        // A link that goes nowhere: follow it by hand, up to 64 hops.
                        let mut cur = PathBuf::from(&at);
                        for _ in 0..64 {
                            let Ok(next) = std::fs::read_link(&cur) else { break };
                            let next = if next.is_absolute() { next } else { cur.parent().unwrap_or(Path::new("/")).join(next) };
                            let next = PathBuf::from(resolve("/", &next.to_string_lossy()));
                            let done = !std::fs::symlink_metadata(&next).is_ok_and(|m| m.file_type().is_symlink());
                            cur = next;
                            if done {
                                break;
                            }
                        }
                        Ok(Some(join(&cur.to_string_lossy(), &rest)))
                    }
                };
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                rest.insert(0, base_name(&at));
                at = dir_name(&at);
            }
            Err(_) => {
                return match crate::platform::canonicalize(&at) {
                    Ok(real) if real.to_string_lossy() != at => Ok(Some(join(&real.to_string_lossy(), &rest))),
                    Ok(_) => Ok(None),
                    Err(_) => Err(()),
                };
            }
        }
    }
    Ok(None)
}

fn resolve_once(n: &str) -> Resolved {
    if dot_segment(n) {
        return Resolved::refused(nfc(n), None);
    }
    if cfg!(windows) {
        return resolve_once_win32(n);
    }
    let mut i = nfc(n);
    i = collapse_slashes(&i);
    i = strip_data_volume(&i);
    if automount(&i) {
        return Resolved { lexical: automount_spelling(&i), canonical: None, skipped: true, surfaced: None };
    }
    let real = match real_path(&i) {
        Ok(real) => real,
        Err(()) => return Resolved::refused(i, None),
    };
    let Some(real) = real else { return Resolved { lexical: i.clone(), canonical: Some(i), skipped: false, surfaced: None } };
    let s = strip_data_volume(&lead_slashes_to_one(&real));
    if network_share(&s) || automount(&s) || volfs(&s) {
        return Resolved::refused(i, Some(automount_spelling(&nfc(&s))));
    }
    if dot_segment(&s) {
        return Resolved::refused(i, None);
    }
    Resolved { lexical: i, canonical: Some(nfc(&collapse_slashes(&s))), skipped: false, surfaced: None }
}

fn lead_slashes_to_one(e: &str) -> String {
    let rest = e.trim_start_matches('/');
    if e.len() - rest.len() >= 2 { format!("/{rest}") } else { e.to_string() }
}

fn backslashed(n: &str) -> String {
    let rest = n.trim_start_matches(['\\', '/']);
    let unc = n.len() - rest.len() >= 2;
    let mut out = String::with_capacity(n.len());
    if unc {
        out.push_str("\\\\");
    }
    let mut last = false;
    for c in (if unc { rest } else { n }).chars() {
        let sep = c == '\\' || c == '/';
        if !(sep && last) {
            out.push(if sep { '\\' } else { c });
        }
        last = sep;
    }
    out
}

lre!(pub(super) device_namespace_re, r"^[\\/]{2}[?.][\\/]");
fn device_namespace(e: &str) -> bool {
    device_namespace_re().is_match(e)
}

lre!(pub(super) host_dot_re, r"^([\\/]{2,})([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*)\.(?=[\\/]|$)");
fn drop_host_dot(e: &str) -> String {
    let Some(c) = host_dot_re().captures(e) else { return e.to_string() };
    let (Some(lead), Some(host)) = (c.get(1), c.get(2)) else { return e.to_string() };
    if host.as_str().to_lowercase() == "wsl.localhost" {
        return e.to_string();
    }
    let first = lead.as_str().chars().next().unwrap_or('\\');
    format!("{first}{first}{}{}", host.as_str(), &e[host.end() + 1..])
}

lre!(pub(super) trailing_dot_re, r"[. ](?=[\\/]|$)");

lre!(pub(super) verbatim_drive_re, r"^[\\/]{2}\?[\\/]([A-Za-z]:[\\/].*)$");
lre!(pub(super) verbatim_unc_re, r"^[\\/]{2}\?[\\/]UNC[\\/](.+)$", "i");
fn verbatim_stripped(n: &str) -> Option<String> {
    if !device_namespace(n) {
        return Some(n.to_string());
    }
    if let Some(drive) = verbatim_drive_re().captures(n).and_then(|c| c.get(1)) {
        return Some(drive.as_str().to_string());
    }
    verbatim_unc_re().captures(n).and_then(|c| c.get(1)).map(|unc| format!("\\\\{}", unc.as_str()))
}

fn resolve_once_win32(n: &str) -> Resolved {
    let mut i = nfc(n);
    let rest = i.trim_start_matches(['\\', '/']);
    if i.len() - rest.len() >= 3 {
        let first = i.chars().next().unwrap_or('\\');
        i = format!("{first}{first}{rest}");
    }
    if device_namespace(&i) || nt_prefix(&i) {
        return Resolved::refused(i, None);
    }
    i = drop_host_dot(&i);
    if trailing_dot_re().is_match(&i) {
        return Resolved::refused(i, None);
    }
    if network_share(&i) {
        return Resolved { lexical: backslashed(&i), canonical: None, skipped: true, surfaced: None };
    }
    i = backslashed(&i);
    let real = match real_path(&i) {
        Ok(real) => real,
        Err(()) => return Resolved::refused(i, None),
    };
    let Some(real) = real else { return Resolved { lexical: i.clone(), canonical: Some(i), skipped: false, surfaced: None } };
    let Some(s) = verbatim_stripped(&real) else { return Resolved::refused(i, None) };
    if network_share(&s) || automount(&s) || volfs(&s) {
        return Resolved::refused(i, Some(nfc(&backslashed(&s))));
    }
    if dot_segment(&s) || trailing_dot_re().is_match(&s) {
        return Resolved::refused(i, None);
    }
    Resolved { lexical: i, canonical: Some(nfc(&backslashed(&s))), skipped: false, surfaced: None }
}

pub fn resolve_path(n: &str) -> Resolved {
    crate::bash_ast::jsre::checked(|| resolve_path_inner(n)).unwrap_or_else(|_| Resolved::refused(nfc(n), None))
}

fn resolve_path_inner(n: &str) -> Resolved {
    let mut first: Option<Resolved> = None;
    let mut r = n.to_string();
    for step in 0..8 {
        let a = resolve_once(&r);
        let o = first.get_or_insert_with(|| a.clone()).clone();
        if a.skipped {
            return if step == 0 { a } else { Resolved::refused(o.lexical, None) };
        }
        let Some(canonical) = a.canonical.clone() else {
            return if step == 0 { a } else { Resolved { lexical: o.lexical, ..a } };
        };
        if canonical == r {
            match std::fs::symlink_metadata(&r) {
                Ok(m) if m.file_type().is_symlink() => return Resolved::refused(o.lexical, (r != n).then(|| r.clone())),
                Ok(_) => {}
                Err(e) if matches!(e.kind(), std::io::ErrorKind::NotFound) || crate::platform::errno(&e) == Some(libc::ENOTDIR) => {
                    // win32: a missing leaf is believed only when its folder resolves or is missing too.
                    if cfg!(windows) {
                        if let Err(u) = crate::platform::canonicalize(dir_name(&r)) {
                            if !(matches!(u.kind(), std::io::ErrorKind::NotFound) || crate::platform::errno(&u) == Some(libc::ENOTDIR)) {
                                return Resolved::refused(o.lexical, (r != n).then(|| r.clone()));
                            }
                        }
                    }
                }
                Err(_) => return Resolved::refused(o.lexical, (r != n).then(|| r.clone())),
            }
            return Resolved { lexical: o.lexical, canonical: Some(r), skipped: false, surfaced: None };
        }
        r = canonical;
    }
    let o = first.expect("one pass ran");
    Resolved::refused(o.lexical, (r != n).then(|| r.clone()))
}

fn within(s: &str, r: &str, fold_case: bool) -> bool {
    let (s, r) = if fold_case { (s.to_lowercase(), r.to_lowercase()) } else { (s.to_string(), r.to_string()) };
    if s == r {
        return true;
    }
    let with_sep = if r.ends_with(SEP) { r } else { format!("{r}{SEP}") };
    s.starts_with(&with_sep)
}

pub fn inside(n: &Resolved, e: &Resolved) -> bool {
    if n.unresolved() {
        return true;
    }
    let c = |a: &str, b: &str| within(a, b, true);
    if e.unresolved() {
        if n.skipped {
            return true;
        }
        if c(&n.lexical, &e.lexical) || n.canonical.as_deref().is_some_and(|x| c(x, &e.lexical)) {
            return true;
        }
        if let Some(surfaced) = &e.surfaced {
            if c(&n.lexical, surfaced) || n.canonical.as_deref().is_some_and(|x| c(x, surfaced)) {
                return true;
            }
        }
        return false;
    }
    if n.skipped && !e.skipped {
        return true;
    }
    if n.skipped || e.skipped {
        return c(&n.lexical, &e.lexical);
    }
    c(&n.lexical, &e.lexical) || c(n.canonical.as_deref().unwrap_or(""), e.canonical.as_deref().unwrap_or("")) || short_names_within(n.canonical.as_deref().unwrap_or(""), e.canonical.as_deref().unwrap_or(""))
}

fn short_names_within(n: &str, e: &str) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let (i, o) = (long_names(n), long_names(e));
    if i == n && o == e {
        return false;
    }
    within(&nfc(&backslashed(&i)), &nfc(&backslashed(&o)), true)
}

fn unexpandable(e: &str) -> bool {
    network_share(e) || automount(e) || device_namespace(e)
}

fn long_names(e: &str) -> String {
    if unexpandable(e) {
        return e.to_string();
    }
    let (mut r, mut tail) = (e.to_string(), String::new());
    loop {
        if !dot_segment(&r) {
            if let Ok(real) = crate::platform::canonicalize(&r) {
                let real = real.to_string_lossy().into_owned();
                let a = if tail.is_empty() {
                    real
                } else if real.ends_with(SEP) {
                    format!("{real}{tail}")
                } else {
                    format!("{real}{SEP}{tail}")
                };
                return if unexpandable(&a) { e.to_string() } else { a };
            }
        }
        let s = dir_name(&r);
        if s == r {
            return e.to_string();
        }
        tail = if tail.is_empty() { base_name(&r) } else { format!("{}{SEP}{tail}", base_name(&r)) };
        r = s;
    }
}

pub fn same_or_inside(n: &Resolved, e: &Resolved) -> bool {
    if n.unresolved() || e.unresolved() || n.skipped != e.skipped {
        return false;
    }
    if n.skipped {
        return within(&n.lexical, &e.lexical, false);
    }
    within(n.canonical.as_deref().unwrap_or(""), e.canonical.as_deref().unwrap_or(""), false)
}

fn dot_git_present(dir: &Path) -> bool {
    let git = dir.join(".git");
    match std::fs::symlink_metadata(&git) {
        Ok(m) if m.file_type().is_symlink() => std::fs::metadata(&git).is_ok_and(|m| m.is_dir() || m.is_file()),
        Ok(m) => m.is_dir() || m.is_file(),
        Err(_) => false,
    }
}

pub fn git_root(path: &str) -> Option<String> {
    let mut at = resolve("/", path);
    loop {
        if dot_git_present(Path::new(&at)) {
            return Some(nfc(&at));
        }
        let up = dir_name(&at);
        if up == at {
            return None;
        }
        at = up;
    }
}

fn read_capped(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(1_048_576).read_to_string(&mut text).ok()?;
    Some(text)
}

pub fn canonical_root(root: &str) -> String {
    let git = Path::new(root).join(".git");
    if !std::fs::symlink_metadata(&git).is_ok_and(|m| m.is_file()) {
        return root.to_string();
    }
    let Some(file) = read_capped(&git) else { return root.to_string() };
    linked_main(root, &file).unwrap_or_else(|| root.to_string())
}

fn linked_main(root: &str, git_file: &str) -> Option<String> {
    let line = git_file.trim();
    let gitdir = line.strip_prefix("gitdir:")?.trim();
    let u = resolve(root, gitdir);
    let common = read_capped(&Path::new(&u).join("commondir"))?;
    let common = common.trim();
    let h = resolve(&u, common);
    if resolve("/", &dir_name(&u)) != join(&h, "worktrees") {
        return None;
    }
    let back = read_capped(&Path::new(&u).join("gitdir"))?;
    let back = back.trim();
    let want = if cfg!(windows) { join(&real_or_self(root), ".git") } else { format!("{}/.git", real_or_self(root)) };
    if real_or_self(&resolve(&u, back)) != want {
        return None;
    }
    if base_name(&h) != ".git" {
        return if dot_git_present(Path::new(&h)) { None } else { Some(nfc(&h)) };
    }
    Some(nfc(&dir_name(&h)))
}

fn real_or_self(p: &str) -> String {
    crate::platform::canonicalize(p).map(|r| r.to_string_lossy().into_owned()).unwrap_or_else(|_| p.to_string())
}

pub fn main_checkout(path: &str) -> Option<String> {
    git_root(path).map(|root| canonical_root(&root))
}

pub fn linked_worktree(path: &str) -> bool {
    git_root(path).is_some_and(|root| main_checkout(path).as_deref() != Some(root.as_str()))
}

#[derive(Clone, Debug, Default)]
pub struct Session {
    pub worktree_path: Option<String>,
    pub original_cwd: Option<String>,
    pub live_launch_anchor: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Facts {
    pub session: Option<Session>,
    pub process_cwd: String,
    pub host_fence: bool,
    pub home: String,
}

impl Facts {
    pub fn noun(&self, root: &str) -> (&'static str, &'static str) {
        if self.session.as_ref().and_then(|s| s.worktree_path.as_deref()) == Some(root) {
            ("This session", "a worktree-isolated session's")
        } else {
            ("This agent", "a worktree-isolated agent's")
        }
    }

    fn pinned(&self, root: &str) -> Option<String> {
        if !linked_worktree(root) {
            return None;
        }
        let t = resolve_path(root);
        let top = git_root(root)?;
        if automount_spelling(&strip_data_volume(&top)) != t.lexical {
            return None;
        }
        main_checkout(root)
    }

    pub fn locate(&self, dir: &str, root: &str) -> Located {
        let n = resolve_path(dir);
        let o = self.session.as_ref();
        let mut starts: Vec<String> = if o.and_then(|s| s.worktree_path.as_deref()) == Some(root) {
            o.and_then(|s| s.original_cwd.clone()).into_iter().collect()
        } else {
            std::iter::once(self.process_cwd.clone()).chain(o.and_then(|s| s.original_cwd.clone())).collect()
        };
        starts.retain(|h| !h.is_empty());
        dedupe(&mut starts);
        let anchor = o.and_then(|s| s.live_launch_anchor.clone()).filter(|a| !a.is_empty());
        let anchor_network = anchor.as_deref().is_some_and(|c| network_share(c) || automount(c));
        let from_anchor: Vec<String> = match &anchor {
            Some(c) if !anchor_network => [git_root(c), main_checkout(c)].into_iter().flatten().collect(),
            _ => vec![],
        };
        let pinned = self.pinned(root);
        let mut roots: Vec<String> = Vec::new();
        for h in &starts {
            if network_share(h) || automount(h) {
                roots.push(h.clone());
            } else {
                roots.push(git_root(h).unwrap_or_else(|| h.clone()));
                roots.extend(main_checkout(h));
            }
        }
        roots.extend(from_anchor.iter().cloned());
        if let (Some(c), true) = (&anchor, from_anchor.is_empty()) {
            roots.push(c.clone());
        }
        roots.extend(pinned);
        dedupe(&mut roots);
        let roots: Vec<Resolved> = roots.iter().map(|h| resolve_path(h)).collect();
        if !roots.iter().any(|h| inside(&n, h)) {
            return Located { dir: n, worktree: None, roots, escaped: false };
        }
        let worktree = resolve_path(root);
        let escaped = !same_or_inside(&n, &worktree);
        Located { dir: n, worktree: Some(worktree), roots, escaped }
    }

    pub fn above_shared(&self, dir: &str, root: &str) -> bool {
        let located = self.locate(dir, root);
        if same_or_inside(&located.dir, &resolve_path(root)) {
            return false;
        }
        located.roots.iter().any(|a| {
            if !a.unresolved() && !a.skipped {
                return inside(a, &located.dir);
            }
            [located.dir.canonical.as_deref(), Some(located.dir.lexical.as_str())].into_iter().flatten().any(|u| {
                let m = u.to_lowercase();
                [Some(a.lexical.as_str()), a.surfaced.as_deref()].into_iter().flatten().any(|s| {
                    let i = s.to_lowercase();
                    i == m || i.starts_with(&if m.ends_with(SEP) { m.clone() } else { format!("{m}{SEP}") })
                })
            })
        })
    }

    pub fn escapes(&self, dir: &str, root: &str) -> bool {
        self.locate(dir, root).escaped
    }
}

fn dedupe(list: &mut Vec<String>) {
    let mut seen = std::collections::HashSet::new();
    list.retain(|x| seen.insert(x.clone()));
}

#[derive(Clone, Debug)]
pub struct Located {
    pub dir: Resolved,
    pub worktree: Option<Resolved>,
    pub roots: Vec<Resolved>,
    pub escaped: bool,
}

lre!(pub(super) proc_re, r"(^|[\\/])proc[\\/](self|thread-self|\d+)([\\/]|$)", "i");
lre!(pub(super) dev_fd_re, r"(^|[\\/])dev[\\/](fd|stdin|stdout|stderr)([\\/]|$)", "i");
lre!(pub(super) dot_here_re, r"[\\/]\.(?=[\\/]|$)");
lre!(pub(super) multi_slash_re, r"[\\/]{2,}");

pub fn process_path(e: &str) -> bool {
    let t = dot_here_re().replace_all(e, "");
    let t = multi_slash_re().replace_all(&t, "/");
    proc_re().is_match(&t) || dev_fd_re().is_match(&t)
}

lre!(pub(super) system_volumes_re, r"^[\\/]System[\\/]Volumes[\\/]", "i");
lre!(pub(super) volumes_re, r"^[\\/]Volumes[\\/]", "i");
lre!(pub(super) cygdrive_re, r"(^|[\\/])proc[\\/]cygdrive([\\/]|$)", "i");
lre!(pub(super) up_root_re, r"^[\\/]\.\.[\\/]");

pub fn unknowable(e: &str) -> bool {
    system_volumes_re().is_match(e) || volumes_re().is_match(e) || cygdrive_re().is_match(e) || up_root_re().is_match(e) || unc_shape(e) || e.contains('~')
}

pub fn judge_path(e: &str, cwd: &str, need_absolute: bool, has_glob: bool, home: &str) -> Option<String> {
    use crate::bash_ast::analyze::has_placeholder;
    if has_placeholder(e) || e.contains("{}") || e.contains('\0') || e != e.trim() || process_path(e) || unknowable(e) || dot_segment(e) || (has_glob && super::argv::glob_index(e).is_some()) {
        return None;
    }
    if need_absolute && !is_absolute(e) {
        return None;
    }
    let a = expand(e, cwd, home);
    if process_path(&a) || (unknowable(&a) && (is_absolute(e) || !unknowable(cwd))) {
        return None;
    }
    Some(a)
}

fn expand(e: &str, base: &str, home: &str) -> String {
    let i = e.trim();
    if i.is_empty() {
        return nfc(&resolve("/", base));
    }
    if i == "~" {
        return nfc(&normalize(home));
    }
    if let Some(rest) = i.strip_prefix("~/") {
        return nfc(&resolve(home, rest));
    }
    let converted = if cfg!(windows) && i.len() > 2 && i.as_bytes()[0] == b'/' && i.as_bytes()[1].is_ascii_alphabetic() && i.as_bytes()[2] == b'/' {
        crate::bash_ast::perm::git_bash_to_win32(i)
    } else {
        i.to_string()
    };
    let i = converted.as_str();
    if is_absolute(i) { nfc(&resolve("/", i)) } else { nfc(&resolve(base, i)) }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) struct Tmp(PathBuf);

    impl Tmp {
        pub(crate) fn new() -> Tmp {
            static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!("wtguard-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::SeqCst)));
            std::fs::create_dir_all(&path).unwrap();
            Tmp(crate::platform::canonicalize(&path).unwrap())
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub(crate) fn fixture() -> (Tmp, String, String) {
        let dir = Tmp::new();
        let main = dir.path().join("main");
        std::fs::create_dir_all(main.join(".git/worktrees/wt")).unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}/.git/worktrees/wt\n", main.display())).unwrap();
        std::fs::write(main.join(".git/worktrees/wt/commondir"), "../..\n").unwrap();
        std::fs::write(main.join(".git/worktrees/wt/gitdir"), format!("{}/.git\n", wt.display())).unwrap();
        let (m, w) = (main.to_string_lossy().into_owned(), wt.to_string_lossy().into_owned());
        (dir, m, w)
    }

    #[test]
    fn a_linked_worktree_knows_its_main_checkout() {
        let (_dir, main, wt) = fixture();
        assert_eq!(git_root(&wt).as_deref(), Some(wt.as_str()));
        assert_eq!(main_checkout(&wt).as_deref(), Some(main.as_str()));
        assert!(linked_worktree(&wt));
        assert!(!linked_worktree(&main));
    }

    #[test]
    fn a_back_link_that_does_not_point_home_is_not_believed() {
        let (_dir, main, wt) = fixture();
        std::fs::write(format!("{main}/.git/worktrees/wt/gitdir"), "/elsewhere/.git\n").unwrap();
        assert_eq!(main_checkout(&wt).as_deref(), Some(wt.as_str()));
        assert!(!linked_worktree(&wt));
    }

    #[test]
    fn the_shared_checkout_is_outside_the_worktree_and_inside_its_roots() {
        let (_dir, main, wt) = fixture();
        let facts = Facts { process_cwd: main.clone(), home: "/home/u".into(), ..Facts::default() };
        assert!(facts.escapes(&main, &wt));
        assert!(facts.escapes(&format!("{main}/src"), &wt));
        assert!(!facts.escapes(&wt, &wt));
        assert!(!facts.escapes(&format!("{wt}/deep/er"), &wt));
        assert!(!facts.escapes("/tmp/scratch-nowhere", &wt));
    }

    #[test]
    fn a_directory_above_the_shared_checkout_reaches_into_it() {
        let (dir, main, wt) = fixture();
        let facts = Facts { process_cwd: main.clone(), home: "/home/u".into(), ..Facts::default() };
        let parent = dir.path().to_string_lossy().into_owned();
        assert!(facts.above_shared(&parent, &wt));
        assert!(!facts.above_shared(&format!("{wt}/x"), &wt));
        assert!(!facts.above_shared("/tmp/scratch-nowhere", &wt));
    }

    #[test]
    fn spellings_the_layer_cannot_vouch_for_are_refused() {
        for bad in ["/proc/self/cwd", "/dev/fd/3", "/Volumes/x", "~user/x", "//host/share", "a/../b"] {
            assert_eq!(judge_path(bad, "/work", false, false, "/home/u"), None, "{bad}");
        }
        let joined = if cfg!(windows) { "\\work\\sub\\dir" } else { "/work/sub/dir" };
        assert_eq!(judge_path("sub/dir", "/work", false, false, "/home/u").as_deref(), Some(joined));
        assert_eq!(judge_path("~/x", "/work", false, false, "/home/u").as_deref(), None);
        assert_eq!(judge_path("rel", "/work", true, false, "/home/u"), None);
        assert_eq!(judge_path("*.c", "/work", false, true, "/home/u"), None);
    }

    #[test]
    fn node_path_helpers_match() {
        assert_eq!(dir_name("/a/b/"), "/a");
        assert_eq!(dir_name("/a"), "/");
        assert_eq!(dir_name("a"), ".");
        assert_eq!(base_name("/a/b/"), "b");
        assert_eq!(resolve("/w", "../x/./y"), if cfg!(windows) { "\\x\\y" } else { "/x/y" });
        assert_eq!(strip_data_volume("/System/Volumes/Data/Users/me"), "/Users/me");
        assert_eq!(automount_spelling("/net/HOST./x"), "/net/host/x");
    }
}
