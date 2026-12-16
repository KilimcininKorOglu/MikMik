pub(crate) mod case;
pub(crate) mod credentials;
pub(crate) mod discover;
pub(crate) mod env;
pub(crate) mod fence;
pub(crate) mod graders;
pub(crate) mod init;
pub(crate) mod mocks;
pub(crate) mod report;
pub(crate) mod results;
pub(crate) mod run;
pub(crate) mod target;
pub(crate) mod trust;

use std::path::{Component, Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) message: String,
    pub(crate) telemetry: Option<String>,
    pub(crate) code: Option<String>,
}

impl Refusal {
    pub(crate) fn new(message: impl Into<String>, telemetry: impl Into<String>) -> Self {
        Refusal { message: message.into(), telemetry: Some(telemetry.into()), code: None }
    }

    pub(crate) fn plain(message: impl Into<String>) -> Self {
        Refusal { message: message.into(), telemetry: None, code: None }
    }

    pub(crate) fn with_code(mut self, code: Option<String>) -> Self {
        self.code = code;
        self
    }

    pub(crate) fn is_refusal(&self) -> bool {
        self.telemetry.is_some()
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refusal {}

pub(crate) fn errno_code(error: &std::io::Error) -> Option<String> {
    let raw = crate::platform::errno(&error)?;
    let name = match raw {
        libc::ENOENT => "ENOENT",
        libc::ENOTDIR => "ENOTDIR",
        libc::EISDIR => "EISDIR",
        libc::EACCES => "EACCES",
        libc::EPERM => "EPERM",
        libc::EEXIST => "EEXIST",
        libc::ELOOP => "ELOOP",
        libc::ENAMETOOLONG => "ENAMETOOLONG",
        libc::EIO => "EIO",
        libc::EBUSY => "EBUSY",
        libc::EMFILE => "EMFILE",
        libc::ENFILE => "ENFILE",
        libc::ENOTEMPTY => "ENOTEMPTY",
        libc::EXDEV => "EXDEV",
        libc::EROFS => "EROFS",
        libc::EAGAIN => "EAGAIN",
        libc::EINVAL => "EINVAL",
        libc::ENXIO => "ENXIO",
        libc::ENODEV => "ENODEV",
        libc::ETIMEDOUT => "ETIMEDOUT",
        #[cfg(unix)]
        libc::ESTALE => "ESTALE",
        _ => return None,
    };
    Some(name.to_string())
}

pub(crate) fn is_missing(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::NotFound
}

pub(crate) fn is_access_error(error: &std::io::Error) -> bool {
    matches!(
        errno_code(error).as_deref(),
        Some("EACCES" | "EPERM" | "ENOENT" | "ENOTDIR" | "ELOOP" | "ENAMETOOLONG" | "EIO" | "ENXIO" | "ENODEV" | "ESTALE")
    )
}

pub(crate) fn io_message(error: &std::io::Error, syscall: &str, path: &Path) -> String {
    match errno_code(error) {
        Some(code) => {
            let text = error.to_string();
            let description = text.split(" (os error").next().unwrap_or(&text).to_lowercase();
            format!("{code}: {description}, {syscall} '{}'", path.display())
        }
        None => error.to_string(),
    }
}

pub(crate) fn quote_name(text: &str) -> String {
    const LIMIT: usize = 120;
    let units: Vec<u16> = text.encode_utf16().collect();
    let cut = if units.len() > LIMIT {
        let mut head = &units[..LIMIT];
        if matches!(head[LIMIT - 1], 0xD800..=0xDBFF) {
            head = &head[..LIMIT - 1];
        }
        format!("{}...", String::from_utf16_lossy(head))
    } else {
        text.to_string()
    };
    ascii_escape(&serde_json::to_string(&cut).unwrap_or_default())
}

pub(crate) fn ascii_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if (' '..='~').contains(&ch) {
            out.push(ch);
        } else {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    out
}

pub(crate) fn one_line(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_run = false;
    for ch in text.chars() {
        let control = ch.is_control() || is_format_char(ch) || ch == '\u{2028}' || ch == '\u{2029}';
        if control {
            if !in_run {
                out.push(' ');
            }
            in_run = true;
        } else {
            out.push(ch);
            in_run = false;
        }
    }
    out
}

pub(crate) fn is_format_char(ch: char) -> bool {
    matches!(ch,
        '\u{00AD}' | '\u{0600}'..='\u{0605}' | '\u{061C}' | '\u{06DD}' | '\u{070F}' | '\u{0890}'..='\u{0891}'
        | '\u{08E2}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}'
        | '\u{2066}'..='\u{206F}' | '\u{FEFF}' | '\u{FFF9}'..='\u{FFFB}' | '\u{110BD}' | '\u{110CD}'
        | '\u{13430}'..='\u{1343F}' | '\u{1BCA0}'..='\u{1BCA3}' | '\u{1D173}'..='\u{1D17A}' | '\u{E0001}'
        | '\u{E0020}'..='\u{E007F}')
}

pub(crate) fn strictly_inside(base: &Path, path: &Path) -> bool {
    base != path && path.starts_with(base)
}

pub(crate) fn is_within(path: &Path, base: &Path) -> bool {
    path == base || strictly_inside(base, path)
}

pub(crate) fn resolve_lexically(base: &Path, rel: &str) -> PathBuf {
    let joined = base.join(rel);
    let mut out = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::RootDir | Component::Prefix(_) => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        out.push("/");
    }
    out
}

pub(crate) fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
}

fn folded_segments(path: &str) -> Option<Vec<&str>> {
    if !path.starts_with('/') {
        return None;
    }
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    Some(out)
}

fn fold_segment(part: &str) -> String {
    part.chars()
        .filter(|ch| !matches!(ch, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'))
        .collect::<String>()
        .to_uppercase()
        .to_lowercase()
}

fn is_map_entry(parts: &[&str]) -> bool {
    (parts.len() == 2 && fold_segment(parts[0]) == "net")
        || (parts.len() == 3 && fold_segment(parts[0]) == "network" && fold_segment(parts[1]) == "servers")
}

fn is_bare_net(path: &str) -> bool {
    folded_segments(path).is_some_and(|parts| parts.len() == 1 && parts[0].eq_ignore_ascii_case("net"))
}

fn is_network_root(path: &str) -> bool {
    folded_segments(path).is_some_and(|parts| parts.first().is_some_and(|first| first.eq_ignore_ascii_case("network")))
}

fn is_volfs(path: &str) -> bool {
    folded_segments(path).is_some_and(|parts| {
        parts.first().is_some_and(|first| {
            matches!(first.to_ascii_lowercase().as_str(), ".vol" | ".file" | ".nofollow" | ".resolve")
        })
    })
}

fn auto_master_maps_home() -> bool {
    if !cfg!(target_os = "macos") {
        return false;
    }
    std::fs::read_to_string("/etc/auto_master").is_ok_and(|text| {
        text.lines().any(|line| {
            let line = line.split('#').next().unwrap_or("").trim();
            let mut fields = line.split_whitespace();
            matches!((fields.next(), fields.next()), (Some("/home"), Some(_)))
        })
    })
}

fn in_automount_map(path: &str) -> bool {
    let Some(parts) = folded_segments(path) else { return false };
    (2..=parts.len().min(3)).any(|len| is_map_entry(&parts[..len]))
}

pub(crate) fn is_automounter_path(path: &str) -> bool {
    in_automount_map(path) || is_bare_net(path) || is_network_root(path) || is_volfs(path)
}

pub(crate) fn is_automount_map_dir(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let parts: Vec<&str> = path.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    let Some(first) = parts.first() else { return false };
    if parts.len() > 3 || parts.contains(&"..") {
        return false;
    }
    if is_map_entry(&parts) {
        return true;
    }
    let first = first.to_lowercase();
    parts.len() <= 2 && (first == "net" || first == "network" || (first == "home" && parts.len() == 1))
}

fn is_network_reaching(path: &str) -> bool {
    path.starts_with("//")
        || path.starts_with("\\\\")
        || is_automounter_path(path)
        || (auto_master_maps_home() && folded_segments(path).is_some_and(|parts| parts.first() == Some(&"home")))
}

pub(crate) fn vet_repo_path(base: &Path, rel: &str, label: &str, anchors: &[PathBuf]) -> Result<(), Refusal> {
    let resolved = resolve_lexically(base, rel);
    let resolved_text = resolved.to_string_lossy();
    let shown = quote_name(rel);
    let unc_like = |path: &str| is_automounter_path(path) && !in_automount_map(path);
    if unc_like(rel) || unc_like(&resolved_text) {
        return Err(Refusal::new(
            format!("{label}: {shown} is an automounter path (macOS /Network, or the bare /net root) \u{2014} refusing it (a lookup there is a network request)"),
            "plugin eval: a repo-authored path is an automounter path \u{2014} refusing it",
        ));
    }
    let anchors_ok = anchors.iter().all(|anchor| is_network_reaching(&anchor.join(&*resolved_text).to_string_lossy()));
    if is_network_reaching(&resolved_text) && anchors_ok {
        return Err(Refusal::new(
            format!("{label}: {shown} is a network-reaching path (UNC / automount) \u{2014} refusing it"),
            "plugin eval: a repo-authored path is network-reaching \u{2014} refusing it",
        ));
    }
    match walk_links(&resolved) {
        LinkWalk::Resolved(path) => {
            if is_automount_map_dir(&path.to_string_lossy()) {
                return Err(Refusal::new(
                    format!("{label}: {shown} leads to an automounter map directory (/net, /net/<host>; macOS /Network, /home) \u{2014} refusing it (naming anything in it asks the automounter or a host)"),
                    "plugin eval: a repo-authored path lands on an automounter map directory \u{2014} refusing it",
                ));
            }
            Ok(())
        }
        LinkWalk::Absent => Ok(()),
        LinkWalk::Ambiguous => Err(Refusal::new(
            format!("{label}: {shown} passes through a link whose target the operating system may resolve to a different folder than the one Claude Code checked (for example, a target that is not valid UTF-8, or on Windows one with \"..\" after a folder name or too many links in a row) \u{2014} refusing it. Point each link on the way straight at its folder with a plain full path"),
            "plugin eval: a repo-authored path has a link the OS may resolve elsewhere \u{2014} refusing it",
        )),
        LinkWalk::Unexaminable => Err(Refusal::new(
            format!("{label}: {shown} passes through a component that cannot be examined (unreadable, a link or junction whose target does not exist, or a symlink chain too long to follow) \u{2014} refusing it (it could not be vetted)"),
            "plugin eval: a repo-authored path has an unexaminable component \u{2014} refusing it",
        )),
        LinkWalk::Network => Err(Refusal::new(
            format!("{label}: {shown} passes through a symlink to a network-reaching path (or a dotted one that cannot be vetted) \u{2014} refusing it"),
            "plugin eval: a repo-authored path links to a network-reaching path \u{2014} refusing it",
        )),
    }
}

enum LinkWalk {
    Resolved(PathBuf),
    Absent,
    Ambiguous,
    Unexaminable,
    Network,
}

fn walk_links(path: &Path) -> LinkWalk {
    let mut pending: Vec<std::ffi::OsString> =
        path.components().filter_map(|c| match c { Component::Normal(p) => Some(p.to_os_string()), _ => None }).collect();
    pending.reverse();
    // The walk starts at the path's root (with its drive on Windows).
    let mut current: PathBuf = path.components().take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir)).collect();
    if current.as_os_str().is_empty() {
        current = PathBuf::from("/");
    }
    let mut hops = 0usize;
    while let Some(part) = pending.pop() {
        if part == ".." {
            current.pop();
            continue;
        }
        if part == "." {
            continue;
        }
        let next = current.join(&part);
        let meta = match std::fs::symlink_metadata(&next) {
            Ok(meta) => meta,
            Err(error) => {
                return match errno_code(&error).as_deref() {
                    Some("ENOENT" | "ENOTDIR") => LinkWalk::Absent,
                    _ => LinkWalk::Unexaminable,
                }
            }
        };
        if !meta.file_type().is_symlink() {
            current = next;
            continue;
        }
        hops += 1;
        if hops > 40 {
            return LinkWalk::Unexaminable;
        }
        let Ok(target) = std::fs::read_link(&next) else { return LinkWalk::Unexaminable };
        if target.to_str().is_none() {
            return LinkWalk::Ambiguous;
        }
        let target_text = target.to_string_lossy();
        let absolute = resolve_lexically(&current, &target_text);
        if is_network_reaching(&target_text) || is_network_reaching(&absolute.to_string_lossy()) {
            return LinkWalk::Network;
        }
        if !pending.is_empty() && std::fs::metadata(&next).is_err() {
            return LinkWalk::Unexaminable;
        }
        if target.has_root() {
            // A rooted target restarts at its root: its own drive, or on
            // Windows the current drive for a `\x` one.
            let root: PathBuf = target.components().take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir)).collect();
            current = current.join(root);
        }
        let mut parts: Vec<std::ffi::OsString> =
            target.components().filter_map(|c| match c {
                Component::Normal(p) => Some(p.to_os_string()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            }).collect();
        parts.reverse();
        pending.extend(parts);
    }
    LinkWalk::Resolved(current)
}

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const MAX_CONCURRENCY: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
enum JsonOpt {
    Stdout,
    File(String),
}

#[derive(Clone, Debug, Default)]
struct EvalOptions {
    case: Option<String>,
    tag: Option<Vec<String>>,
    runs: Option<String>,
    concurrency: Option<String>,
    model: Option<String>,
    judge_model: Option<String>,
    max_cost_usd: Option<String>,
    output_dir: Option<String>,
    eval_dir: Option<String>,
    json: Option<JsonOpt>,
    threshold: Option<String>,
    allow_tools: Option<Vec<String>>,
    disallow_tools: Option<Vec<String>>,
    scaffold: Option<bool>,
    trust_plugin: bool,
    ablation: Option<String>,
    mocks: Option<String>,
    allow_real_servers: bool,
    keep_temp: bool,
    verbose: bool,
    report: Option<String>,
    publish_report: bool,
    publish: bool,
}

#[derive(Debug)]
enum Invocation {
    Eval { target: Option<String>, options: EvalOptions },
    Init { name: Option<String>, options: init::InitOptions },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Arity {
    Flag,
    Required,
    Optional,
    Variadic,
}

const EVAL_OPTIONS: [(&str, Option<char>, Arity); 25] = [
    ("--case", None, Arity::Required),
    ("--tag", None, Arity::Variadic),
    ("--runs", None, Arity::Required),
    ("--concurrency", Some('j'), Arity::Required),
    ("--model", None, Arity::Required),
    ("--judge-model", None, Arity::Required),
    ("--max-cost-usd", None, Arity::Required),
    ("--output-dir", None, Arity::Required),
    ("--eval-dir", None, Arity::Required),
    ("--json", None, Arity::Optional),
    ("--threshold", None, Arity::Required),
    ("--allow-tools", None, Arity::Variadic),
    ("--disallow-tools", None, Arity::Variadic),
    ("--scaffold", None, Arity::Flag),
    ("--no-scaffold", None, Arity::Flag),
    ("--trust-plugin", None, Arity::Flag),
    ("--ablation", None, Arity::Required),
    ("--mocks", None, Arity::Required),
    ("--allow-real-servers", None, Arity::Flag),
    ("--keep-temp", None, Arity::Flag),
    ("--verbose", None, Arity::Flag),
    ("--report", None, Arity::Required),
    ("--publish-report", None, Arity::Flag),
    ("--no-publish", None, Arity::Flag),
    ("--cowork", None, Arity::Flag),
];

const INIT_OPTIONS: [(&str, Option<char>, Arity); 4] = [
    ("--bare", None, Arity::Flag),
    ("--interactive", Some('i'), Arity::Flag),
    ("--interview", None, Arity::Flag),
    ("--eval-dir", None, Arity::Required),
];

type Occurrence = (&'static str, Vec<String>, bool);

fn scan_options(
    args: &[String],
    table: &[(&'static str, Option<char>, Arity)],
    stop_at: Option<&str>,
) -> (Vec<Occurrence>, Vec<String>, Option<usize>) {
    let mut found: Vec<Occurrence> = Vec::new();
    let mut operands = Vec::new();
    let mut index = 0;
    let mut ended = false;
    while index < args.len() {
        let arg = &args[index];
        if ended || arg == "-" || !arg.starts_with('-') {
            if !ended && operands.is_empty() && stop_at == Some(arg.as_str()) {
                return (found, operands, Some(index));
            }
            operands.push(arg.clone());
            index += 1;
            continue;
        }
        if arg == "--" {
            ended = true;
            index += 1;
            continue;
        }
        let (name, inline): (String, Option<String>) = if let Some(rest) = arg.strip_prefix("--") {
            match rest.split_once('=') {
                Some((name, value)) => (format!("--{name}"), Some(value.to_string())),
                None => (arg.clone(), None),
            }
        } else {
            let short = arg.chars().nth(1).unwrap_or('-');
            let long = table.iter().find(|(_, s, _)| *s == Some(short)).map(|(l, _, _)| l.to_string());
            let tail: String = arg.chars().skip(2).collect();
            match long {
                Some(long) => (long, (!tail.is_empty()).then_some(tail)),
                None => {
                    index += 1;
                    continue;
                }
            }
        };
        let Some(&(long, _, arity)) = table.iter().find(|(l, _, _)| *l == name) else {
            index += 1;
            continue;
        };
        index += 1;
        match arity {
            Arity::Flag => found.push((long, Vec::new(), true)),
            Arity::Required => {
                let value = match inline {
                    Some(value) => value,
                    None => {
                        let value = args.get(index).cloned().unwrap_or_default();
                        index += 1;
                        value
                    }
                };
                found.push((long, vec![value], true));
            }
            Arity::Optional => match inline {
                Some(value) => found.push((long, vec![value], true)),
                None => match args.get(index) {
                    Some(next) if !next.starts_with('-') => {
                        found.push((long, vec![next.clone()], true));
                        index += 1;
                    }
                    _ => found.push((long, Vec::new(), false)),
                },
            },
            Arity::Variadic => {
                let mut values = Vec::new();
                match inline {
                    Some(value) => values.push(value),
                    None => {
                        if let Some(value) = args.get(index) {
                            values.push(value.clone());
                            index += 1;
                        }
                    }
                }
                while let Some(next) = args.get(index).filter(|next| !next.starts_with('-')) {
                    values.push(next.clone());
                    index += 1;
                }
                found.push((long, values, true));
            }
        }
    }
    (found, operands, None)
}

fn eval_options(found: &[Occurrence]) -> EvalOptions {
    let mut options = EvalOptions { publish: true, ..Default::default() };
    for (name, values, has_value) in found {
        let value = values.first().cloned();
        let append = |list: &mut Option<Vec<String>>| list.get_or_insert_with(Vec::new).extend(values.iter().cloned());
        match *name {
            "--case" => options.case = value,
            "--tag" => append(&mut options.tag),
            "--runs" => options.runs = value,
            "--concurrency" => options.concurrency = value,
            "--model" => options.model = value,
            "--judge-model" => options.judge_model = value,
            "--max-cost-usd" => options.max_cost_usd = value,
            "--output-dir" => options.output_dir = value,
            "--eval-dir" => options.eval_dir = value,
            "--json" => options.json = Some(if *has_value { JsonOpt::File(value.unwrap_or_default()) } else { JsonOpt::Stdout }),
            "--threshold" => options.threshold = value,
            "--allow-tools" => append(&mut options.allow_tools),
            "--disallow-tools" => append(&mut options.disallow_tools),
            "--scaffold" => options.scaffold = Some(true),
            "--no-scaffold" => options.scaffold = Some(false),
            "--trust-plugin" => options.trust_plugin = true,
            "--ablation" => options.ablation = value,
            "--mocks" => options.mocks = value,
            "--allow-real-servers" => options.allow_real_servers = true,
            "--keep-temp" => options.keep_temp = true,
            "--verbose" => options.verbose = true,
            "--report" => options.report = value,
            "--publish-report" => options.publish_report = true,
            "--no-publish" => options.publish = false,
            _ => {}
        }
    }
    options
}

fn parse_invocation(args: &[String]) -> Invocation {
    let (found, operands, init_at) = scan_options(args, &EVAL_OPTIONS, Some("init"));
    let parent = eval_options(&found);
    if let Some(at) = init_at {
        let (found, operands, _) = scan_options(&args[at + 1..], &INIT_OPTIONS, None);
        let mut options = init::InitOptions::default();
        for (name, values, _) in &found {
            match *name {
                "--bare" => options.bare = true,
                "--interactive" | "--interview" => options.force_interactive = true,
                "--eval-dir" => options.eval_dir = values.first().cloned(),
                _ => {}
            }
        }
        if options.eval_dir.is_none() {
            options.eval_dir = parent.eval_dir.clone();
        }
        return Invocation::Init { name: operands.into_iter().next(), options };
    }
    Invocation::Eval { target: operands.into_iter().next(), options: parent }
}

fn js_parse_float(text: &str) -> f64 {
    let trimmed = text.trim_start();
    for (prefix, value) in [("Infinity", f64::INFINITY), ("+Infinity", f64::INFINITY), ("-Infinity", f64::NEG_INFINITY)] {
        if trimmed.starts_with(prefix) {
            return value;
        }
    }
    let re = regex::Regex::new(r"^[+-]?(\d+\.?\d*|\.\d+)([eE][+-]?\d+)?").expect("float pattern");
    re.find(trimmed).and_then(|found| found.as_str().parse().ok()).unwrap_or(f64::NAN)
}

fn js_parse_count(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.encode_utf16().count() <= 32 {
        let exponent = regex::Regex::new(r"^[+-]?(\d+(\.\d*)?|\.\d+)[eE][+-]?\d+$").expect("exponent pattern");
        if exponent.is_match(trimmed) {
            let value: f64 = trimmed.parse().unwrap_or(f64::NAN);
            return if value.fract() == 0.0 { value } else { f64::NAN };
        }
        let grouped = regex::Regex::new(r"^[+-]?\d{1,3}([_,\u{00A0}\u{202F} ])\d{3}(?:[_,\u{00A0}\u{202F} ]\d{3})*$").expect("group pattern");
        if let Some(found) = grouped.captures(trimmed) {
            let separator = found.get(1).and_then(|m| m.as_str().chars().next());
            let separators = |ch: &char| matches!(ch, '_' | ',' | '\u{00A0}' | '\u{202F}' | ' ');
            if trimmed.chars().filter(separators).all(|ch| Some(ch) == separator) {
                let digits: String = trimmed.chars().filter(|ch| !separators(ch)).collect();
                return digits.parse::<i64>().map_or(f64::NAN, |n| n as f64);
            }
        }
    }
    let sign = if trimmed.starts_with('-') { -1.0 } else { 1.0 };
    let digits: String = trimmed.trim_start_matches(['+', '-']).chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return f64::NAN;
    }
    sign * digits.parse::<f64>().unwrap_or(f64::NAN)
}

fn eval_unavailable() -> bool {
    use serde_json::Value;
    match crate::config::growthbook_feature("tengu_sharded_snowflake") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => flag,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|n| n != 0.0 && !n.is_nan()),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(_) | Value::Object(_)) => true,
    }
}

pub(crate) fn run(args: &[String], settings: Option<&str>, sources: Option<&str>, bare: bool) -> i32 {
    if eval_unavailable() {
        eprintln!("`plugin eval` is currently unavailable");
        return 1;
    }
    match parse_invocation(args) {
        Invocation::Init { name, options } => init::init(
            name.as_deref(),
            &options,
            init::InitTerminal::current(),
            &init::ProcessLauncher,
            &mut std::io::stdout(),
            &mut std::io::stderr(),
        ),
        Invocation::Eval { target, options } => {
            if let Some(mode) = &options.ablation {
                if mode != "none" && mode != "with-without" {
                    eprintln!("--ablation must be \"none\" or \"with-without\"");
                    return 1;
                }
            }
            let cwd = cwd();
            let loaded = crate::config::load_settings(&cwd, settings, sources, bare).merged;
            let api = crate::api::ApiClient::from_settings(&loaded, None, false).map(Arc::new).map_err(|error| error.to_string());
            let deps = run::production_deps(api);
            let mut host = Host::real(deps);
            handle(target.as_deref(), &options, &mut host)
        }
    }
}

struct Host {
    run_suite: Box<dyn FnMut(discover::Discovered, run::SuiteOptions) -> run::SuiteOutcome>,
    publisher: Box<dyn report::ReportPublisher>,
    trusted: Box<dyn FnMut(trust::TrustRequest<'_>) -> trust::Trust>,
    org_pin: Box<dyn FnMut() -> Option<String>>,
    out: Box<dyn Write>,
    err: Box<dyn Write>,
    interrupt: Arc<AtomicBool>,
    signal: Arc<Mutex<Option<&'static str>>>,
}

impl Host {
    fn real(deps: run::RunDeps) -> Self {
        Host {
            run_suite: Box::new(move |discovered: discover::Discovered, options: run::SuiteOptions| {
                tokio::task::block_in_place(|| {
                    tokio::runtime::Handle::current().block_on(run::run_suite(discovered, options, &deps))
                })
            }),
            publisher: Box::new(report::ClaudeAiPublisher),
            trusted: Box::new(trust::trusted),
            org_pin: Box::new(|| {
                tokio::task::block_in_place(|| tokio::runtime::Handle::current().block_on(org_pin_refusal()))
            }),
            out: Box::new(std::io::stdout()),
            err: Box::new(std::io::stderr()),
            interrupt: Arc::new(AtomicBool::new(false)),
            signal: Arc::new(Mutex::new(None)),
        }
    }
}

pub(crate) async fn org_pin_refusal() -> Option<String> {
    let required = match crate::managed_settings::pinned_orgs() {
        Ok(Some(required)) => required,
        Ok(None) | Err(_) => return None,
    };
    if required.is_empty() {
        return Some(
            "forceLoginOrgUUID in managed settings is set to an empty array.\nNo organizations are permitted. This is almost certainly a misconfiguration.\nContact your administrator."
                .into(),
        );
    }
    if !crate::mcp_login::first_party_provider() {
        return None;
    }
    let wanted = if required.len() == 1 {
        format!("organization {}", required[0])
    } else {
        format!("one of these organizations: {}", required.join(", "))
    };
    match crate::oauth::organization_uuid().await {
        None => Some(format!(
            "Unable to verify organization for the current authentication token.\nThis machine requires {wanted} but the token could not be validated.\nThis may be a network error, or the token may have been revoked.\nTry again, or run: claude auth login"
        )),
        Some(org) if required.contains(&org) => None,
        Some(org) => Some(format!(
            "Your authentication token belongs to organization {org},\nbut this machine requires {wanted}.\n\nLog in with a permitted organization: claude auth login"
        )),
    }
}

fn blocked_marketplace(plugin_id: &str) -> Option<String> {
    let (_, market) = plugin_id.rsplit_once('@')?;
    let known: serde_json::Value = std::fs::read_to_string(crate::plugin_market::known_path())
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())?;
    let source = known.get(market)?.get("source")?;
    (!crate::plugin_market::recommend_source_allowed(source)).then(|| market.to_string())
}

fn terminal_text(text: &str) -> String {
    crate::policy_helpers::strip_ansi(text)
        .chars()
        .filter(|ch| *ch == '\t' || *ch == '\n' || !(ch.is_control() || is_format_char(*ch) || matches!(ch, '\u{2028}' | '\u{2029}')))
        .collect()
}

fn interrupted_exit(signal: Option<&str>) -> i32 {
    if signal == Some("SIGTERM") {
        143
    } else {
        130
    }
}

fn watch_signals(host: &Host) -> Option<tokio::task::JoinHandle<()>> {
    let handle = tokio::runtime::Handle::try_current().ok()?;
    let interrupt = host.interrupt.clone();
    let signal = host.signal.clone();
    Some(handle.spawn(async move {
        use crate::platform::{SIGINT, SIGTERM};
        let Ok(mut signals) = crate::platform::Signals::new(&[SIGINT, SIGTERM]) else {
            return;
        };
        loop {
            let (name, message) = if signals.recv().await == SIGINT {
                ("SIGINT", "\nInterrupted \u{2014} finishing up\u{2026}\n")
            } else {
                ("SIGTERM", "\nStopped \u{2014} finishing up\u{2026}\n")
            };
            if let Ok(mut held) = signal.lock() {
                held.get_or_insert(name);
            }
            if !interrupt.swap(true, Ordering::SeqCst) {
                eprint!("{message}");
            }
        }
    }))
}

macro_rules! say {
    ($host:ident, $($arg:tt)*) => {{
        let _ = writeln!($host.err, "{}", terminal_text(&format!($($arg)*)));
    }};
}

macro_rules! raw {
    ($host:ident, $($arg:tt)*) => {{
        let _ = writeln!($host.err, $($arg)*);
    }};
}

fn handle(target_arg: Option<&str>, o: &EvalOptions, host: &mut Host) -> i32 {
    let cwd = cwd();
    let mut target_text = target_arg.map(str::to_string).unwrap_or_else(|| cwd.to_string_lossy().into_owned());
    let mut plugin_id: Option<String> = None;
    let mut vouched: Vec<PathBuf> = Vec::new();
    if let Some(named) = target_arg {
        match target::resolve_name(named) {
            target::NameResolution::Ambiguous(matches) => {
                raw!(host,
                    "{}",
                    one_line(&format!(
                        "Error: plugin name \"{named}\" is ambiguous \u{2014} matches {}. Specify the full plugin@marketplace identifier.",
                        matches.join(", ")
                    ))
                );
                return 1;
            }
            target::NameResolution::FolderUnresolved { plugin_id, reason } => {
                raw!(host,
                    "Error: {} cannot be evaluated where sessions load it: no session could load it now. {} Check the marketplace with `claude plugin marketplace list`, or pass ./<dir> to evaluate a directory.",
                    one_line(&plugin_id),
                    one_line(&reason)
                );
                return 1;
            }
            target::NameResolution::Refused(id) => {
                raw!(host,
                    "Error: {} has a recorded install path that {}; reinstall it, or pass ./<dir> to evaluate a directory.",
                    one_line(&id),
                    target::SUSPECT_INSTALL_PATH
                );
                return 1;
            }
            target::NameResolution::Path(root) => target_text = root,
            target::NameResolution::Plugin { root, plugin_id: id, vouched_roots } => {
                target_text = root.to_string_lossy().into_owned();
                plugin_id = Some(id);
                vouched = vouched_roots;
            }
        }
    }
    let runs = o.runs.as_deref().filter(|text| !text.is_empty()).map(js_parse_count);
    if let Some(runs) = runs {
        if runs.fract() != 0.0 || !runs.is_finite() || runs < 1.0 {
            raw!(host, "Error: --runs must be a whole number above 0");
            return 1;
        }
    }
    let threshold = o.threshold.as_deref().filter(|text| !text.is_empty()).map(js_parse_float);
    if let Some(threshold) = threshold {
        if !threshold.is_finite() || !(0.0..=1.0).contains(&threshold) {
            raw!(host, "Error: --threshold must be between 0 and 1");
            return 1;
        }
    }
    if let Some(mode) = &o.mocks {
        if mode != "record" && mode != "off" {
            raw!(host, "Error: --mocks must be record or off");
            return 1;
        }
    }
    let mocks = if o.mocks.as_deref() == Some("off") { run::MocksMode::Off } else { run::MocksMode::Record };
    if let Some(JsonOpt::File(path)) = &o.json {
        if !path.ends_with(".json") {
            if path.is_empty() {
                raw!(host, "Error: --json needs a file path");
            } else {
                raw!(host, "Error: --json output path must end in .json (got '{path}'). If that is your eval target, put it before --json.");
            }
            return 1;
        }
    }
    if o.report.as_deref() == Some("") {
        raw!(host, "Error: --report needs a file path");
        return 1;
    }
    if o.output_dir.as_deref() == Some("") {
        raw!(host, "Error: --output-dir was given an empty path; pass a directory, or omit it to use the default results directory");
        return 1;
    }
    if !o.publish && o.publish_report {
        raw!(host, "Error: --no-publish and --publish-report can't be used together.");
        return 1;
    }
    let max_cost = o.max_cost_usd.as_deref().filter(|text| !text.is_empty()).map(js_parse_float);
    if let Some(max_cost) = max_cost {
        if !max_cost.is_finite() || max_cost < 0.0 {
            raw!(host, "Error: --max-cost-usd must be a number, 0 or more");
            return 1;
        }
    }
    let concurrency_text = o.concurrency.clone().unwrap_or_else(|| "1".into());
    let concurrency = if o.concurrency.is_none() { 1.0 } else { js_number_of(&concurrency_text) };
    if concurrency.fract() != 0.0
        || !concurrency.is_finite()
        || concurrency < 1.0
        || concurrency > MAX_CONCURRENCY as f64
        || !concurrency_text.chars().all(|ch| ch.is_ascii_digit())
        || concurrency_text.is_empty()
    {
        raw!(host, "Error: --concurrency must be a whole number from 1 to {MAX_CONCURRENCY}");
        return 1;
    }
    let concurrency = concurrency as usize;
    let mut ctx = trust::TrustCtx::new();
    let resolved = match target::resolve_target(&target_text, plugin_id.as_deref(), &mut ctx, &vouched) {
        Ok(resolved) => resolved,
        Err(error) => {
            say!(host, "Error: {}", error.message);
            return 1;
        }
    };
    let target::Target { target_dir, plugin_root, untrusted_manifest_dir, target_resolved, enclosing_verdict, target_is_case_file } =
        resolved;
    let unresolved = !target_resolved && plugin_id.is_none();
    let json = o.json.is_some();
    let trust_dir = plugin_root.clone().unwrap_or_else(|| target_dir.clone());
    let verdict = (host.trusted)(trust::TrustRequest {
        plugin_dir: &trust_dir,
        installed_plugin_id: plugin_id.as_deref(),
        trust_plugin_flag: o.trust_plugin,
        can_prompt: !unresolved && trust::can_prompt(json),
    });
    if !verdict.trusted {
        if unresolved {
            say!(host,
                "Error: {} could not be found or read - nothing to evaluate (nothing was loaded or run).",
                trust::display_path(&target_dir.to_string_lossy())
            );
            return 1;
        }
        say!(host, "{}", verdict.message.clone().unwrap_or_default());
        return 1;
    }
    if let Some(message) = (host.org_pin)() {
        say!(host, "Error: {message}");
        return 1;
    }
    if let Some(id) = &plugin_id {
        if crate::plugin_market::recommend_blocked(id) {
            say!(host, "Error: Plugin \"{id}\" is blocked by your organization's policy and cannot be evaluated");
            return 1;
        }
        if let Some(market) = blocked_marketplace(id) {
            say!(host, "Error: Plugin \"{id}\" is from marketplace \"{market}\", which is blocked by your organization's policy");
            return 1;
        }
    }
    let q = match &enclosing_verdict {
        Some(verdict)
            if target_resolved && plugin_root.is_none() && untrusted_manifest_dir.is_none() && plugin_id.is_none() =>
        {
            verdict.clone()
        }
        _ => discover::EnclosingVerdict::default(),
    };
    let adopted_elsewhere = q.adopted.clone().or_else(|| if target_is_case_file { None } else { q.named_only.clone() });
    let refused_above = q.refused.clone();
    let named_only_case = if target_is_case_file { q.named_only.clone() } else { None };
    let other_manifest = if plugin_root.is_none() {
        untrusted_manifest_dir.clone().or_else(|| adopted_elsewhere.clone()).or_else(|| refused_above.clone()).or_else(|| named_only_case.clone())
    } else {
        None
    };
    let mut request = target::EvalDirRequest::scoped(
        o.eval_dir.clone(),
        target::Scope {
            scope_dir: target_dir.clone(),
            scope_is_named_directory: !target_is_case_file,
            trusted_root: plugin_root.clone(),
            other_manifest_dir: other_manifest,
            adopted_above: q.adopted.clone(),
        },
    );
    request.writes_to_plugin = Some(plugin_id.is_none() && o.output_dir.is_none());
    let chosen = match target::resolve_eval_dir(&request) {
        Ok(chosen) => chosen,
        Err(error) => {
            say!(host, "Error: {error}");
            return 1;
        }
    };
    if let Some(warning) = &chosen.warning {
        say!(host, "Warning: {warning}");
    }
    let typed_segments = chosen.value.segments.clone();
    let eval_dir = match target::canonical_eval_dir(plugin_root.as_deref().unwrap_or(&target_dir), chosen.value) {
        Ok(dir) => dir,
        Err(error) => {
            say!(host, "Error: {}", error.message);
            return 1;
        }
    };
    let reason = |dir: &Path, ctx: &trust::TrustCtx| trust::reason(dir, ctx);
    let shown = |dir: &Path| trust::display_path(&dir.to_string_lossy());
    if let Some(manifest) = untrusted_manifest_dir.as_ref().filter(|dir| **dir == target_dir) {
        say!(host,
            "Note: the plugin in {} is NOT loaded \u{2014} {}; each case that would auto-detect it is reported as refused instead of running \u{2014} fix that, or name that directory itself as the target to evaluate it (naming a directory is consent to load)",
            shown(manifest),
            reason(manifest, &ctx)
        );
    }
    let refused_note = untrusted_manifest_dir.clone().filter(|dir| *dir != target_dir).or(refused_above.clone());
    if let Some(dir) = &refused_note {
        say!(host,
            "Note: the plugin in {} is NOT loaded \u{2014} {}; cases run against baseline Claude (unless they load a plugin beneath the target) \u{2014} fix that, or name the plugin directory itself as the target to evaluate it (naming is consent to load)",
            shown(dir),
            reason(dir, &ctx)
        );
    }
    if let Some(dir) = &named_only_case {
        say!(host,
            "Note: the plugin in {} is NOT loaded \u{2014} file ownership cannot be verified where it lives, so a plugin outside the consulted scope is not adopted; only {} is scanned and cases run against baseline Claude (unless they load a plugin beneath the target) \u{2014} run from within that plugin, or target the plugin directory",
            shown(dir),
            target_dir.display()
        );
    }
    if let Some(dir) = &adopted_elsewhere {
        let real_cwd = discover::real_cwd(&mut ctx);
        let place = if is_within(&target_dir, &real_cwd) { "above the working directory" } else { "outside the consulted scope" };
        say!(host,
            "Note: the plugin in {} ({place}) is NOT loaded \u{2014} only {} is scanned and cases run against baseline Claude (unless they load a plugin beneath the target); run from that plugin's directory or target it to evaluate it",
            shown(dir),
            target_dir.display()
        );
    }
    if let Some(root) = plugin_root.as_ref().filter(|root| **root != target_dir && plugin_id.is_none()) {
        say!(host, "Evaluating plugin {} (the target is inside it; the plugin is loaded for the run)", root.display());
    }
    if eval_dir.source == target::EvalDirSource::Manifest && !json {
        say!(host,
            "Using eval directory {}/ from {}",
            eval_dir.display_dir(),
            eval_dir.manifest_path.as_deref().map(shown).unwrap_or_default()
        );
    }
    let watcher = watch_signals(host);
    let no_scaffold = o.scaffold.map(|scaffold| !scaffold);
    if no_scaffold == Some(false) {
        raw!(host, "Note: --scaffold runs each case's scaffold_script as you. Only use it on case files you (or your org) authored.");
    }
    let code = run_and_report(
        o,
        host,
        &mut ctx,
        RunPlan {
            target_text: &target_text,
            target_dir: &target_dir,
            plugin_root: plugin_root.as_deref(),
            untrusted_manifest_dir: untrusted_manifest_dir.as_deref(),
            plugin_id: plugin_id.as_deref(),
            target_resolved,
            target_is_case_file,
            adopted_elsewhere: adopted_elsewhere.as_deref(),
            q_adopted: q.adopted.as_deref(),
            eval_dir: &eval_dir,
            typed_segments: &typed_segments,
            runs,
            threshold,
            max_cost,
            concurrency,
            mocks,
            no_scaffold: no_scaffold.unwrap_or(true),
        },
    );
    if let Some(watcher) = watcher {
        watcher.abort();
    }
    code
}

fn js_number_of(text: &str) -> f64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    trimmed.parse::<f64>().unwrap_or(f64::NAN)
}

struct RunPlan<'a> {
    target_text: &'a str,
    target_dir: &'a Path,
    plugin_root: Option<&'a Path>,
    untrusted_manifest_dir: Option<&'a Path>,
    plugin_id: Option<&'a str>,
    target_resolved: bool,
    target_is_case_file: bool,
    adopted_elsewhere: Option<&'a Path>,
    q_adopted: Option<&'a Path>,
    eval_dir: &'a target::EvalDir,
    typed_segments: &'a [String],
    runs: Option<f64>,
    threshold: Option<f64>,
    max_cost: Option<f64>,
    concurrency: usize,
    mocks: run::MocksMode,
    no_scaffold: bool,
}

fn run_and_report(o: &EvalOptions, host: &mut Host, ctx: &mut trust::TrustCtx, plan: RunPlan<'_>) -> i32 {
    let threshold = plan.threshold.unwrap_or(1.0);
    let json = o.json.is_some();
    let started_at = chrono::Utc::now();
    let ablation = match o.ablation.as_deref() {
        Some("none") => run::Ablation::None,
        Some(_) => run::Ablation::WithWithout,
        None if plan.plugin_id.is_some() => run::Ablation::WithWithout,
        None => run::Ablation::Auto,
    };
    let filters = discover::Filters { case_glob: o.case.clone(), tags: o.tag.clone() };
    let decided = plan.plugin_id.is_some() || plan.target_resolved;
    let discover_options = discover::DiscoverOptions {
        eval_dir_segments: plan.eval_dir.segments.clone(),
        frame_root: plan.plugin_root.map(Path::to_path_buf),
        adoption_decided: decided,
        consent_decided: decided,
        target_screened: true,
    };
    let discovered = match discover::discover(plan.target_text, &filters, &discover_options, ctx) {
        Ok(discovered) => discovered,
        Err(error) => {
            say!(host, "Error: {}", error.message);
            return 1;
        }
    };
    let err_line: run::Sink =
        if json { Arc::new(|_: &str| {}) as run::Sink } else { Arc::new(|line: &str| eprintln!("{}", one_line(line))) as run::Sink };
    let suite_options = run::SuiteOptions {
        started_at,
        runs: plan.runs.map(|runs| runs as u32),
        threshold,
        concurrency: plan.concurrency,
        max_cost_usd: plan.max_cost,
        ablation,
        allow_tools: o.allow_tools.clone().unwrap_or_default(),
        disallow_tools: o.disallow_tools.clone().unwrap_or_default(),
        model: o.model.clone(),
        judge_model: o.judge_model.clone(),
        no_scaffold: plan.no_scaffold,
        keep_temp: o.keep_temp,
        keep_failed_runs: !json,
        verbose: o.verbose,
        mocks: plan.mocks,
        allow_real_servers: o.allow_real_servers,
        artifact_publish: None,
        allow_flag_overrides: None,
        eval_dir_segments: plan.eval_dir.segments.clone(),
        frame_root: plan.plugin_root.map(Path::to_path_buf),
        interrupt: host.interrupt.clone(),
        on_line: err_line,
        on_notice: Arc::new(|line: &str| eprintln!("{}", one_line(line))),
    };
    let outcome = (host.run_suite)(discovered, suite_options);
    let run::SuiteOutcome {
        report: aggregate,
        exit_code,
        errors,
        ablation: ran_ablation,
        root,
        suite,
        resolved_cases,
        auth_preflight_failed,
        git_preflight_failed,
    } = outcome;
    let aborted = host.interrupt.load(Ordering::SeqCst);
    let signal_cell = host.signal.clone();
    let signal = move || host_signal(&signal_cell);
    let root_text = root.to_string_lossy().into_owned();
    let pairs: Vec<(&case::Case, &results::CaseReport)> = resolved_cases.iter().map(|(found, report)| (found, report)).collect();
    let tags = o.tag.clone();
    let checked = results::check_result(
        &results::ResultInputs {
            aggregate: &aggregate,
            resolved_cases: &pairs,
            root: &root_text,
            ablation: ran_ablation.as_str(),
            plugin_id: plan.plugin_id,
            model_override: o.model.as_deref(),
            judge_model: o.judge_model.as_deref(),
            case_filter: o.case.as_deref(),
            tag_filters: tags.as_deref(),
            threshold,
        },
        &mut host.err,
    );
    let result_value = checked.result.to_value();
    let json_target = |opt: &JsonOpt| match opt {
        JsonOpt::Stdout => results::JsonTarget::Stdout,
        JsonOpt::File(path) => results::JsonTarget::File(path.clone()),
    };
    let report_options = report::ReportOptions {
        report: o.report.as_deref(),
        publish_report: o.publish_report,
        publish: o.publish,
        output_dir_given: o.output_dir.is_some(),
    };
    let cwd = cwd();
    if aggregate.cases.is_empty() && errors.is_empty() && !aggregate.partial && !aborted {
        let mut filters: Vec<String> = Vec::new();
        if let Some(glob) = o.case.as_deref().filter(|glob| !glob.is_empty()) {
            filters.push(format!("--case \"{glob}\""));
        }
        for tag in o.tag.iter().flatten() {
            filters.push(format!("--tag \"{tag}\""));
        }
        let matching = if filters.is_empty() { String::new() } else { format!(" matching {}", filters.join(" ")) };
        say!(host, "No eval cases found{matching} under {}.", plan.target_dir.display());
        if !json {
            let flag = plan.eval_dir.source == target::EvalDirSource::Flag;
            let guidance = match filters.first() {
                Some(first) => {
                    let what = if filters.len() > 1 { "the filters".to_string() } else { first.split(' ').next().unwrap_or(first.as_str()).to_string() };
                    format!("Run without {what} to see all cases.\n")
                }
                None => {
                    let base = plan.plugin_root.unwrap_or(plan.target_dir);
                    let mut text = format!(
                        "Cases are expected in a {}/ directory under {} ({}), each case a directory containing case.yaml or prompt.md.\n",
                        plan.eval_dir.display_dir(),
                        base.display(),
                        plan.eval_dir.origin()
                    );
                    if let Some(root) = plan.plugin_root.filter(|root| *root != plan.target_dir) {
                        text.push_str(&target::only_scanned_hint(plan.target_dir, root, plan.eval_dir));
                    }
                    if let Some(manifest) = plan.untrusted_manifest_dir {
                        text.push_str(&format!(
                            "The plugin manifest in {} was not consulted ({}){}.\n",
                            manifest.display(),
                            trust::reason(manifest, ctx),
                            if flag {
                                " (so its layout did not frame --eval-dir either)"
                            } else {
                                "; pass --eval-dir to name the directory"
                            }
                        ));
                    }
                    if let Some(other) = plan.adopted_elsewhere {
                        if Some(other) == plan.q_adopted {
                            text.push_str(&format!(
                                "A plugin manifest of yours outside the consulted scope, in {}, was not consulted; {}.\n",
                                other.display(),
                                if flag {
                                    "target that plugin directly if it is the one you mean"
                                } else {
                                    "pass --eval-dir here, or target that plugin directly if it is the one you mean"
                                }
                            ));
                        } else {
                            text.push_str(&format!(
                                "A plugin manifest outside the consulted scope, in {}, was not consulted (whether it is yours cannot be verified here); {}.\n",
                                other.display(),
                                if flag { "evaluate that plugin from your own copy if it is yours" } else { "pass --eval-dir here" }
                            ));
                        }
                    }
                    let mut text = terminal_text(&text);
                    if plan.plugin_id.is_none() {
                        let suffix = plan.eval_dir.flag_suffix();
                        text.push_str(&format!(
                            "Run `claude plugin eval init{suffix}` for a guided interview, or `claude plugin eval init --bare <name>{suffix}` to scaffold a blank case.\n"
                        ));
                    }
                    text
                }
            };
            let _ = host.err.write_all(guidance.as_bytes());
        } else if let Some(opt) = &o.json {
            let written = results::emit_json(&json_target(opt), &checked, None, &cwd, &mut host.out, &mut host.err);
            if let (true, JsonOpt::File(path)) = (written, opt) {
                let _ = writeln!(host.out, "Wrote {path}");
            }
        }
        finish_report(host, report_options, &result_value, None, None, &cwd);
        if host.interrupt.load(Ordering::SeqCst) {
            return interrupted_exit(signal());
        }
        return 1;
    }
    let eval_root = if plan.plugin_id.is_some() { None } else { suite };
    let base = if plan.plugin_id.is_some() { cwd.clone() } else { eval_root.clone().unwrap_or_else(|| root.clone()) };
    let vet_base = plan.plugin_id.is_none() && plan.target_is_case_file && plan.plugin_root.is_none();
    let segments: Vec<String> = match (plan.plugin_id, plan.eval_dir.source) {
        (Some(_), target::EvalDirSource::Manifest) => vec![target::DEFAULT_EVAL_DIR.to_string()],
        (Some(_), target::EvalDirSource::Flag) => plan.typed_segments.to_vec(),
        _ => plan.eval_dir.segments.clone(),
    };
    let results_segments = results::results_segments(&segments, eval_root.is_some(), &aggregate.started_at);
    let results_dir = match &o.output_dir {
        Some(dir) => PathBuf::from(dir),
        None => results_segments.iter().fold(base.clone(), |acc, part| acc.join(part)),
    };
    if plan.plugin_id.is_some() && o.output_dir.is_none() {
        if let Some(problem) = target::results_overlap(&base, &results_segments) {
            say!(host,
                "Warning: results are written under {}: {problem} \u{2014} files written there may be loaded as plugin components; pass --output-dir to write elsewhere",
                segments.iter().fold(base.clone(), |acc, part| acc.join(part)).display()
            );
        }
    }
    let text = results::result_json_text(&result_value);
    let mut withheld_failure = false;
    let should_write = !aggregate.cases.is_empty() || errors.is_empty();
    let mut results_written = true;
    if should_write {
        let mut created: Vec<PathBuf> = Vec::new();
        let written: Result<(), (String, bool)> = (|| {
            if o.output_dir.is_none() {
                let mut options =
                    target::OutputBaseOptions { vet_ownership: if vet_base { Some(&mut *ctx) } else { None }, ..Default::default() };
                target::make_output_base(&base, &results_segments, &mut created, &mut options)
                    .map_err(|error| (error.message, error.escapes))?;
                if created.last() != Some(&results_dir) {
                    return Err((
                        format!(
                            "results directory {} already existed \u{2014} a default results directory is always new; refusing to write into it",
                            results_dir.display()
                        ),
                        true,
                    ));
                }
            } else {
                std::fs::create_dir_all(&results_dir)
                    .map_err(|error| (io_message(&error, "mkdir", &results_dir), false))?;
            }
            results::write_output(&results_dir.join(results::AGGREGATE_FILE), &format!("{text}\n"), o.output_dir.is_none())
                .map_err(|error| (error.message, false))?;
            match mocks::record::adopt_report_recordings(&results_dir, &aggregate, o.output_dir.is_none()) {
                Ok(lines) => {
                    for line in lines {
                        let _ = writeln!(host.err, "{}", terminal_text(&line));
                    }
                }
                Err(error) => {
                    let _ = writeln!(
                        host.err,
                        "{}",
                        terminal_text(&format!(
                        "warning: agent-mock recordings not written \u{2014} adopt nothing from {}: {}",
                        results_dir.join("mock-recordings").display(),
                        error.message.split(['\r', '\n']).filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" ")
                        ))
                    );
                }
            }
            Ok(())
        })();
        if let Err((message, escapes)) = written {
            target::rollback_created(&created);
            if escapes || !created.is_empty() {
                results_written = false;
            }
            say!(host, "warning: could not write results: {message}");
        }
    }
    if let Some(opt) = &o.json {
        for error in &errors {
            raw!(host, "\u{2717} {}", one_line(&format!("{}: {}", error.file.display(), error.error)));
        }
        if !errors.is_empty() && !auth_preflight_failed && !git_preflight_failed {
            raw!(host, "Couldn't load {} case {}", errors.len(), if errors.len() == 1 { "file" } else { "files" });
        }
        let written = results::emit_json(&json_target(opt), &checked, Some(&text), &cwd, &mut host.out, &mut host.err);
        if written {
            if let JsonOpt::File(path) = opt {
                let _ = writeln!(host.out, "Wrote {path}");
            }
        } else if exit_code == 0 {
            withheld_failure = true;
        }
    } else if !(auth_preflight_failed || git_preflight_failed) {
        let summary = results::summary_output(&aggregate, errors.len(), threshold, o.keep_temp);
        let _ = host.out.write_all(summary.as_bytes());
        let _ = host.out.flush();
    }
    let default_dir = (!aggregate.cases.is_empty() && results_written).then(|| results_dir.clone());
    let verify_base = base.clone();
    let verify_segments = results_segments.clone();
    let verify = move || -> Result<(), String> {
        let mut verify_ctx = trust::TrustCtx::new();
        let mut options = target::OutputBaseOptions {
            vet_ownership: if vet_base { Some(&mut verify_ctx) } else { None },
            create: false,
            absent_ends_chain: false,
        };
        target::make_output_base(&verify_base, &verify_segments, &mut Vec::new(), &mut options).map_err(|error| error.message)
    };
    let verify_ref: Option<&dyn Fn() -> Result<(), String>> = if o.output_dir.is_none() { Some(&verify) } else { None };
    finish_report(host, report_options, &result_value, default_dir.as_deref(), verify_ref, &cwd);
    if host.interrupt.load(Ordering::SeqCst) {
        return interrupted_exit(signal());
    }
    if withheld_failure {
        return 1;
    }
    exit_code
}

fn host_signal(signal: &Mutex<Option<&'static str>>) -> Option<&'static str> {
    signal.lock().ok().and_then(|held| *held)
}

fn finish_report(
    host: &mut Host,
    options: report::ReportOptions<'_>,
    result: &serde_json::Value,
    default_dir: Option<&Path>,
    verify: Option<&dyn Fn() -> Result<(), String>>,
    cwd: &Path,
) {
    report::finish(
        report::ReportRequest {
            options,
            aborted: &host.interrupt,
            result,
            default_report_dir: default_dir,
            verify_default_report_dir: verify,
            cwd,
            env: report::ReportEnv::current(),
            stderr: &mut host.err,
        },
        host.publisher.as_ref(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    struct NoPublish;

    impl report::ReportPublisher for NoPublish {
        fn gate(&self) -> Result<report::PublishGate, String> {
            unreachable!("no report is asked for")
        }
        fn publish(&self, _: &str, _: &report::PublishMeta, _: &AtomicBool) -> Result<Result<String, String>, String> {
            unreachable!("no report is asked for")
        }
    }

    fn args(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn empty_outcome(root: PathBuf) -> run::SuiteOutcome {
        run::SuiteOutcome {
            report: results::SuiteReport {
                claude_version: "2.1.337".into(),
                started_at: "2026-12-08T00:00:00.000Z".into(),
                duration_seconds: 0.0,
                cost_usd: 0.0,
                partial: false,
                partial_reason: None,
                concurrency: None,
                plugins: Vec::new(),
                cases: Vec::new(),
            },
            exit_code: 0,
            errors: Vec::new(),
            ablation: run::Ablation::None,
            root,
            suite: None,
            resolved_cases: Vec::new(),
            auth_preflight_failed: false,
            git_preflight_failed: false,
        }
    }

    fn host(err: Shared, seen: Arc<Mutex<Option<usize>>>) -> Host {
        Host {
            run_suite: Box::new(move |discovered: discover::Discovered, _: run::SuiteOptions| {
                *seen.lock().unwrap() = Some(discovered.cases.len());
                empty_outcome(discovered.root)
            }),
            publisher: Box::new(NoPublish),
            trusted: Box::new(|_: trust::TrustRequest<'_>| trust::Trust { trusted: true, source: Some(trust::TrustSource::Flag), reason: None, message: None }),
            org_pin: Box::new(|| None),
            out: Box::new(Shared::default()),
            err: Box::new(err),
            interrupt: Arc::new(AtomicBool::new(false)),
            signal: Arc::new(Mutex::new(None)),
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("evala-cli-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::platform::canonicalize(&dir).unwrap()
    }

    #[test]
    fn options_parse_the_way_commander_hands_them_over() {
        let Invocation::Eval { target, options } =
            parse_invocation(&args("--tag a b --case x* ./p --json out.json -j3 --no-scaffold --scaffold --no-publish"))
        else {
            panic!("not eval")
        };
        assert_eq!(target.as_deref(), Some("./p"));
        assert_eq!(options.tag, Some(vec!["a".into(), "b".into()]));
        assert_eq!(options.case.as_deref(), Some("x*"));
        assert_eq!(options.json, Some(JsonOpt::File("out.json".into())));
        assert_eq!(options.concurrency.as_deref(), Some("3"));
        assert_eq!(options.scaffold, Some(true));
        assert!(!options.publish);
        let Invocation::Eval { target, options } = parse_invocation(&args("./plugin --json")) else { panic!("not eval") };
        assert_eq!((target.as_deref(), options.json), (Some("./plugin"), Some(JsonOpt::Stdout)));
        let Invocation::Init { name, options } = parse_invocation(&args("--eval-dir q/e init --bare smoke")) else {
            panic!("not init")
        };
        assert_eq!(name.as_deref(), Some("smoke"));
        assert!(options.bare && !options.force_interactive);
        assert_eq!(options.eval_dir.as_deref(), Some("q/e"));
    }

    #[test]
    fn counts_and_floats_parse_like_javascript() {
        assert_eq!(js_parse_count("3"), 3.0);
        assert_eq!(js_parse_count(" 1e1 "), 10.0);
        assert_eq!(js_parse_count("1,000"), 1000.0);
        assert_eq!(js_parse_count("2.5"), 2.0);
        assert!(js_parse_count("abc").is_nan());
        assert_eq!(js_parse_float("0.5x"), 0.5);
        assert!(js_parse_float("x").is_nan());
    }

    #[test]
    fn option_values_are_validated_in_order() {
        let cases = [
            ("--runs 0", "Error: --runs must be a whole number above 0\n"),
            ("--threshold 2", "Error: --threshold must be between 0 and 1\n"),
            ("--mocks replay", "Error: --mocks must be record or off\n"),
            ("--json out.txt", "Error: --json output path must end in .json (got 'out.txt'). If that is your eval target, put it before --json.\n"),
            ("--no-publish --publish-report", "Error: --no-publish and --publish-report can't be used together.\n"),
            ("--max-cost-usd -1", "Error: --max-cost-usd must be a number, 0 or more\n"),
            ("-j 9", "Error: --concurrency must be a whole number from 1 to 8\n"),
            ("-j 2.0", "Error: --concurrency must be a whole number from 1 to 8\n"),
        ];
        for (line, expected) in cases {
            let Invocation::Eval { target, options } = parse_invocation(&args(line)) else { panic!("not eval") };
            let err = Shared::default();
            let code = handle(target.as_deref(), &options, &mut host(err.clone(), Arc::default()));
            assert_eq!((code, err.text()), (1, expected.to_string()), "{line}");
        }
    }

    #[test]
    fn an_empty_suite_explains_where_cases_go() {
        let root = scratch("empty");
        std::fs::create_dir_all(root.join(".claude-plugin")).unwrap();
        std::fs::write(root.join(".claude-plugin/plugin.json"), "{\"name\":\"demo\",\"experimental\":{\"evals\":\"quality/evals\"}}").unwrap();
        let err = Shared::default();
        let seen = Arc::new(Mutex::new(None));
        let options = EvalOptions { publish: true, ..Default::default() };
        let code = handle(Some(&root.to_string_lossy()), &options, &mut host(err.clone(), seen.clone()));
        assert_eq!(code, 1);
        assert_eq!(*seen.lock().unwrap(), Some(0));
        let text = err.text();
        assert!(text.contains(&format!("No eval cases found under {}.\n", root.display())), "{text}");
        assert!(text.ends_with(
            "Run `claude plugin eval init` for a guided interview, or `claude plugin eval init --bare <name>` to scaffold a blank case.\n"
        ), "{text}");
        let filtered = Shared::default();
        let options = EvalOptions { publish: true, case: Some("a*".into()), tag: Some(vec!["t".into()]), ..Default::default() };
        let code = handle(Some(&root.to_string_lossy()), &options, &mut host(filtered.clone(), Arc::default()));
        assert_eq!(code, 1);
        assert!(filtered.text().ends_with(&format!(
            "No eval cases found matching --case \"a*\" --tag \"t\" under {}.\nRun without the filters to see all cases.\n",
            root.display()
        )), "{}", filtered.text());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn an_untrusted_unresolvable_target_says_nothing_ran() {
        let root = scratch("unresolved");
        let gone = root.join("gone");
        let err = Shared::default();
        let mut refusing = host(err.clone(), Arc::default());
        refusing.trusted = Box::new(|_: trust::TrustRequest<'_>| trust::Trust {
            trusted: false,
            source: None,
            reason: Some(trust::TrustRefusal::NoPrompt),
            message: Some("no prompt".into()),
        });
        let options = EvalOptions { publish: true, ..Default::default() };
        assert_eq!(handle(Some(&gone.to_string_lossy()), &options, &mut refusing), 1);
        assert_eq!(
            err.text(),
            format!("Error: {} could not be found or read - nothing to evaluate (nothing was loaded or run).\n", gone.display())
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}
