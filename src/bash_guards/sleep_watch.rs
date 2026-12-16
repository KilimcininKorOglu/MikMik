use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

use serde_json::Value;

use crate::bash_ast::jsre::{re, Re};

pub const MARKER: &str = "CLAUDE_CODE_WATCHED_SLEEP";
const MARKER_ENV: &str = "CLAUDE_CODE_WATCHED_SLEEP=1";
pub const META_KEY: &str = "anthropic/sleepWatch";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Count,
    End,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    pub mode: Mode,
    pub agents_run: bool,
}

pub fn config_from_meta(meta: Option<&Value>) -> Option<Config> {
    let entry = meta?.as_object()?.get(META_KEY)?.as_object()?;
    if entry.get("v") != Some(&Value::from(2)) {
        return None;
    }
    let mode = match entry.get("mode")?.as_str()? {
        "count" => Mode::Count,
        "end" => Mode::End,
        _ => return None,
    };
    let agents_run = match entry.get("agents_run") {
        None => false,
        Some(Value::Bool(true)) => true,
        Some(_) => return None,
    };
    Some(Config { mode, agents_run })
}

tokio::task_local! {
    pub static CALL: Config;
}

pub fn current() -> Option<Config> {
    CALL.try_with(|c| *c).ok()
}

static KEPT: std::sync::Mutex<Vec<u32>> = std::sync::Mutex::new(Vec::new());

pub fn keep_shell(pid: u32) {
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    kept.push(pid);
    let excess = kept.len().saturating_sub(256);
    kept.drain(..excess);
}

pub fn kept_shells() -> Vec<u32> {
    KEPT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

const MIN_SECONDS: f64 = 20.0;
const MAX_COMMAND: usize = 10_000;
const MAX_CANDIDATES: usize = 3;
#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    pub start: usize,
    pub end: usize,
    pub seconds: f64,
    pub argument: String,
}

fn sleep_re() -> &'static Re {
    static R: std::sync::OnceLock<Re> = std::sync::OnceLock::new();
    R.get_or_init(|| re(r"\bsleep +(\d+(?:\.\d*)?)([smhd]?)(?=[ \t]*(?:$|\n|;(?![;&])|&&|\|\|))", ""))
}

pub fn sleeps(command: &str) -> Vec<Found> {
    if command.chars().count() > MAX_COMMAND {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (start, end) in sleep_re().find_all(command) {
        let Some(caps) = sleep_re().captures_from(command, start) else { continue };
        let number = caps.get(1).map_or("", |m| m.as_str());
        let unit = caps.get(2).map_or("", |m| m.as_str());
        let scale = match unit {
            "m" => 60.0,
            "h" => 3600.0,
            "d" => 86400.0,
            _ => 1.0,
        };
        let seconds = number.parse::<f64>().unwrap_or(f64::NAN) * scale;
        if seconds >= MIN_SECONDS {
            out.push(Found { start, end, seconds, argument: format!("{number}{unit}") });
        }
    }
    out
}

fn token_re() -> &'static Re {
    static R: std::sync::OnceLock<Re> = std::sync::OnceLock::new();
    R.get_or_init(|| {
        re(
            r#"^(?:[ \t]+|#[\t -~]*(?=\n)|(\d*(?:>>|>&|>|<)|&>>?)|(&&|\|\||[;&|\n])|((?:[\w./:=,+@%^~*?-]|\$[A-Za-z_!?]|'[\t\n -&(-~]*'|"(?:[\t\n !#%-\[\]-_a-~]|\$[A-Za-z_!?])*")+))"#,
            "",
        )
    })
}

fn keyword_re() -> &'static Re {
    static R: std::sync::OnceLock<Re> = std::sync::OnceLock::new();
    R.get_or_init(|| re(r"^(?:%|(?:if|then|else|elif|fi|case|esac|for|select|while|until|do|done|in|function|time|coproc)$)", ""))
}

fn background_re() -> &'static Re {
    static R: std::sync::OnceLock<Re> = std::sync::OnceLock::new();
    R.get_or_init(|| re(r"[^&>|]&(?![&>])|\\.&", ""))
}

const PLAIN: [&str; 25] = [
    "cd", "disown", "echo", "pwd", "true", "cat", "chmod", "cp", "curl", "date", "head", "ls", "mkdir", "mv", "node", "nohup", "ps", "python",
    "python3", "rm", "setsid", "sleep", "tail", "touch", "wc",
];

pub fn plain_prefix(prefix: &str) -> bool {
    #[derive(PartialEq, Clone, Copy)]
    enum At {
        Statement,
        Word,
        Target,
        Piped,
        Command,
    }
    let mut at = At::Statement;
    let mut simple = true;
    let mut after_word = false;
    let mut pos = 0;
    while pos < prefix.len() {
        let rest = &prefix[pos..];
        let Some(caps) = token_re().captures(rest) else { return false };
        let whole = caps.get(0).map_or("", |m| m.as_str());
        if whole.is_empty() {
            return false;
        }
        let redirect = caps.get(1).map(|m| m.as_str());
        let operator = caps.get(2).map(|m| m.as_str());
        let word = caps.get(3).map(|m| m.as_str());
        if after_word && whole.starts_with('#') {
            return false;
        }
        after_word = word.is_some();
        if let Some(word) = word {
            if at != At::Word && at != At::Target {
                if keyword_re().is_match(word) {
                    return false;
                }
                simple = simple && PLAIN.contains(&word);
            }
            at = At::Word;
        } else if redirect.is_some() {
            if at != At::Word {
                return false;
            }
            at = At::Target;
        } else if operator.is_none() || (operator == Some("\n") && at != At::Word) {
            if at == At::Target && !whole.starts_with([' ', '\t']) {
                return false;
            }
        } else if at != At::Word {
            return false;
        } else if operator == Some("|") {
            at = At::Piped;
        } else if operator == Some("&&") || operator == Some("||") {
            at = At::Command;
        } else if operator == Some("&") || simple {
            at = At::Statement;
            simple = true;
        } else {
            return false;
        }
        pos += whole.len();
    }
    simple && (at == At::Statement || at == At::Command)
}

fn after_re() -> &'static Re {
    static R: std::sync::OnceLock<Re> = std::sync::OnceLock::new();
    R.get_or_init(|| re(r"^[ \t]*[&|]", ""))
}

pub fn find(command: &str) -> Option<Found> {
    if command.contains(MARKER) || crate::bash_guards::sleep_watch::null_redirects_to_dev_null(command) != command {
        return None;
    }
    for found in sleeps(command).into_iter().take(MAX_CANDIDATES) {
        let after = &command[found.end..];
        if !plain_prefix(&command[..found.start]) || (after_re().is_match(after) && background_re().is_match(after)) {
            continue;
        }
        let head = &command[..found.end];
        let simple = matches!(crate::bash_ast::analyze::analyze(head), crate::bash_ast::analyze::Outcome::Simple(_));
        let last = crate::bash_ast::parser::parse(head).root.and_then(|root| last_statement(&root));
        if simple && last.is_some_and(|n| n.ty == "command" && n.start == found.start && n.end == found.end) {
            return Some(found);
        }
    }
    None
}

fn last_statement(node: &crate::bash_ast::N) -> Option<crate::bash_ast::N> {
    if node.ty == "program" || node.ty == "list" {
        return node.children.last().and_then(last_statement);
    }
    Some(node.clone())
}

pub fn null_redirects_to_dev_null(command: &str) -> String {
    if command.contains('<') || command.contains('$') || command.contains('`') {
        return command.to_string();
    }
    static R: std::sync::OnceLock<Re> = std::sync::OnceLock::new();
    let r = R.get_or_init(|| re(r"(\d?&?(?<!>)>+[ \t]*)[Nn][Uu][Ll](?=\s|$|[|&;)\n])", ""));
    r.replace_with(command, |c| format!("{}/dev/null", c.get(1).map_or("", |m| m.as_str())))
}

pub fn mark(command: &str, found: &Found) -> String {
    format!(
        "{}{{ {MARKER_ENV} {} || ( case $? in 141) ;; *) \\builtin exit \"$?\";; esac ); }}{}",
        &command[..found.start],
        &command[found.start..found.end],
        &command[found.end..]
    )
}

pub fn bash_shell(shell: &std::path::Path) -> bool {
    shell.file_name().is_some_and(|n| n == "bash") && std::env::var_os("CLAUDE_CODE_SHELL_PREFIX").is_none_or(|v| v.is_empty())
}

const MIN_REMAINING: f64 = 5.0;
const MIN_ELAPSED: f64 = 3.0;
const MAX_PASSES: u32 = 150;
const RETRY_GAP: u64 = 5;
const EARLY_PASSES: u64 = 10;
const QUIET_PASSES: u32 = 3;
const MAX_PROCESSES: usize = 512;
const MAX_SOCKET_SCANS: usize = 64;
const TICKS_PER_SECOND: f64 = 100.0;
const BUSY_SHARE: f64 = 0.05;
const SIGPIPE_BIT: u64 = 1 << 12;
#[derive(Clone, Debug, PartialEq)]
pub struct Proc {
    pub pid: u32,
    pub name: String,
    pub ppid: u32,
    pub session: u32,
    pub starttime: f64,
    pub cpu_ticks: f64,
}

impl Proc {
    fn key(&self) -> String {
        format!("{}:{}", self.pid, fmt_num(self.starttime))
    }
}

fn fmt_num(v: f64) -> String {
    if v.fract() == 0.0 && v.abs() < 1e15 { format!("{}", v as i64) } else { format!("{v}") }
}

struct StatFields {
    ppid: u32,
    session: u32,
    starttime: f64,
    own: f64,
    children: f64,
}

fn js_number(text: Option<&&str>) -> f64 {
    match text {
        None => f64::NAN,
        Some(t) if t.is_empty() => 0.0,
        Some(t) => t.trim().parse::<f64>().unwrap_or(f64::NAN),
    }
}

fn stat_fields(stat: &str) -> Option<StatFields> {
    let close = stat.rfind(')')?;
    let after = stat.get(close + 2..)?;
    let parts: Vec<&str> = after.splitn(21, ' ').take(20).collect();
    let n = |i: usize| js_number(parts.get(i));
    let (ppid, session, start) = (n(1), n(3), n(19));
    let (own, children) = (n(11) + n(12), n(13) + n(14));
    if parts.len() < 20 || (ppid + session + start + own + children).is_nan() {
        return None;
    }
    Some(StatFields { ppid: ppid as u32, session: session as u32, starttime: start, own, children })
}

fn state_of(stat: &str) -> Option<&str> {
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 2..)?;
    let state = rest.split(' ').next().unwrap_or("");
    (!state.is_empty()).then_some(state)
}

fn comm_of(stat: &str) -> Option<String> {
    let open = stat.find('(')?;
    let close = stat.rfind(')')?;
    if close < open {
        return None;
    }
    let tail = stat.get(close + 2..)?;
    let thirteenth = tail.splitn(14, ' ').take(13).nth(12).unwrap_or("");
    let digits: String = thirteenth.trim_start().chars().enumerate().take_while(|(i, c)| c.is_ascii_digit() || (*i == 0 && (*c == '-' || *c == '+'))).map(|(_, c)| c).collect();
    digits.parse::<i64>().ok()?;
    Some(stat[open + 1..close].to_string())
}

pub enum Stat {
    Text(String),
    Gone,
    Unreadable,
}

enum Look {
    Unreadable,
    Gone,
    Proc(Proc),
}

pub trait Host {
    fn own_pid(&self) -> u32;
    fn pids(&self) -> Vec<u32>;
    fn stat(&self, pid: u32) -> Stat;
    fn start_of_file(&self, rel: &str) -> String;
    fn descriptor_links(&self, pid: u32) -> Option<Vec<String>>;
    fn uptime_seconds(&self) -> f64;
    fn wait_a_second(&self);
    fn end_sleep(&self, pid: u32);
}

fn look(host: &dyn Host, pid: u32) -> Look {
    match host.stat(pid) {
        Stat::Unreadable => Look::Unreadable,
        Stat::Gone => Look::Gone,
        Stat::Text(text) => {
            if text.is_empty() || state_of(&text).is_some_and(|s| s == "Z" || s == "X") {
                return Look::Gone;
            }
            match (stat_fields(&text), comm_of(&text)) {
                (Some(f), Some(name)) => Look::Proc(Proc { pid, name, ppid: f.ppid, session: f.session, starttime: f.starttime, cpu_ticks: f.own + f.children }),
                _ => Look::Unreadable,
            }
        }
    }
}

fn alive(host: &dyn Host, p: &Proc) -> bool {
    match look(host, p.pid) {
        Look::Unreadable => true,
        Look::Gone => false,
        Look::Proc(now) => now.key() == p.key(),
    }
}

fn lineage(p: &Proc, all: &HashMap<u32, Proc>) -> Vec<String> {
    let mut out = vec![p.key()];
    let mut next = all.get(&p.ppid);
    while let Some(o) = next {
        if out.contains(&o.key()) {
            break;
        }
        out.push(o.key());
        next = all.get(&o.ppid);
    }
    out
}

pub fn listening(table: &str) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    for line in table.split('\n') {
        if !listen_row().is_match(line) {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(local), Some(state), Some(inode)) = (fields.get(1), fields.get(3), fields.get(9)) else { continue };
        if *state != "0A" {
            continue;
        }
        let port = local.rsplit(':').next().unwrap_or("");
        if let Ok(port) = u32::from_str_radix(port, 16) {
            out.push((port, (*inode).to_string()));
        }
    }
    out
}

fn listen_row() -> &'static Re {
    static R: std::sync::OnceLock<Re> = std::sync::OnceLock::new();
    R.get_or_init(|| re(r"\s0A\s", ""))
}

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Busy,
    Done,
    Ended { note: Option<String>, waited_ms: u64, count: usize },
    Left(&'static str),
}

static ONE_RUNS: AtomicBool = AtomicBool::new(false);

struct Followed {
    sleeper: Proc,
    had_agents: bool,
    servers: HashSet<String>,
    starters_of_servers: HashSet<String>,
}

pub fn watch(
    host: &dyn Host,
    shell_pid: u32,
    running: &dyn Fn() -> bool,
    seconds: f64,
    argument: &str,
    config: Config,
    kept_shells: &dyn Fn() -> Vec<u32>,
    agents_run: &dyn Fn() -> bool,
) -> Outcome {
    if ONE_RUNS.swap(true, Ordering::SeqCst) {
        return Outcome::Busy;
    }
    struct Release;
    impl Drop for Release {
        fn drop(&mut self) {
            ONE_RUNS.store(false, Ordering::SeqCst);
        }
    }
    let _release = Release;
    let agents = || config.agents_run && agents_run();
    let mut followed: Option<Followed> = None;
    let mut beside: Vec<Proc> = Vec::new();
    let mut count = 0usize;
    let mut quiet = 0u32;
    let mut last_cpu: Option<(u64, f64)> = None;
    let mut not_before = 1u64;
    let (mut second, mut passes) = (1u64, 0u32);
    while passes < MAX_PASSES {
        let this_second = second;
        second += 1;
        host.wait_a_second();
        if !running() || followed.as_ref().is_some_and(|f| !alive(host, &f.sleeper)) {
            return Outcome::Done;
        }
        let mut agents_now = followed.is_some() && agents();
        if agents_now {
            quiet = 0;
            last_cpu = None;
        }
        for p in &beside {
            if agents_now {
                break;
            }
            agents_now = alive(host, p);
        }
        if agents_now || this_second < not_before {
            continue;
        }
        passes += 1;
        let pids = host.pids();
        if pids.len() > MAX_PROCESSES {
            return Outcome::Left("too_many_processes");
        }
        let mut all: Vec<Proc> = Vec::new();
        for pid in pids {
            match look(host, pid) {
                Look::Unreadable => return Outcome::Left("unreadable"),
                Look::Gone => {}
                Look::Proc(p) => all.push(p),
            }
        }
        let Some(own) = all.iter().find(|p| p.pid == host.own_pid()).cloned() else { return Outcome::Left("unreadable") };
        let mut sleeper = followed.as_ref().map(|f| f.sleeper.clone());
        if sleeper.is_none() {
            for p in &all {
                if p.ppid == shell_pid
                    && p.name == "sleep"
                    && host.start_of_file(&format!("{}/cmdline", p.pid)) == format!("sleep\0{argument}\0")
                    && (config.mode == Mode::Count || host.start_of_file(&format!("{}/environ", p.pid)).split('\0').any(|e| e == MARKER_ENV))
                {
                    sleeper = Some(p.clone());
                }
            }
        }
        let Some(sleeper) = sleeper else {
            not_before = this_second + if this_second < EARLY_PASSES { 1 } else { RETRY_GAP };
            continue;
        };
        let elapsed = host.uptime_seconds() - sleeper.starttime / TICKS_PER_SECOND;
        if elapsed < MIN_ELAPSED {
            continue;
        }
        let mut kept: HashSet<u32> = kept_shells().into_iter().collect();
        kept.insert(shell_pid);
        let mut own_sessions: HashSet<u32> = HashSet::from([0]);
        for p in &all {
            if p.starttime <= own.starttime || (p.ppid == own.pid && p.pid == p.session && !kept.contains(&p.pid)) {
                own_sessions.insert(p.session);
            }
        }
        let sleeper_pid = sleeper.pid;
        let others: HashMap<u32, Proc> =
            all.iter().filter(|p| !own_sessions.contains(&p.session) && p.pid != shell_pid && p.pid != sleeper_pid).map(|p| (p.pid, p.clone())).collect();
        let order: Vec<&Proc> = all.iter().filter(|p| others.contains_key(&p.pid)).collect();
        if followed.is_none() {
            let inodes: HashSet<String> = if others.is_empty() {
                HashSet::new()
            } else {
                [host.start_of_file("net/tcp"), host.start_of_file("net/tcp6")]
                    .iter()
                    .flat_map(|t| listening(t))
                    .map(|(_, inode)| format!("socket:[{inode}]"))
                    .collect()
            };
            let mut servers: Vec<&Proc> = Vec::new();
            let scan = if inodes.is_empty() { 0 } else { MAX_SOCKET_SCANS };
            for p in order.iter().take(scan) {
                if host.descriptor_links(p.pid).is_some_and(|links| links.iter().any(|l| inodes.contains(l))) {
                    servers.push(p);
                }
            }
            followed = Some(Followed {
                sleeper: sleeper.clone(),
                had_agents: agents(),
                servers: servers.iter().map(|p| p.key()).collect(),
                starters_of_servers: servers.iter().flat_map(|p| lineage(p, &others)).collect(),
            });
        }
        let f = followed.as_ref().expect("set above");
        beside = Vec::new();
        let mut server_ticks = 0.0;
        for p in &order {
            if f.starters_of_servers.contains(&p.key()) || lineage(p, &others).iter().any(|k| f.servers.contains(k)) {
                server_ticks += p.cpu_ticks;
            } else {
                beside.push((*p).clone());
            }
        }
        if count == 0 {
            count = beside.len();
        }
        if count == 0 && !f.had_agents {
            return Outcome::Done;
        }
        if !beside.is_empty() || agents() {
            quiet = 0;
            last_cpu = None;
            continue;
        }
        let before = last_cpu;
        last_cpu = Some((this_second, server_ticks));
        if let Some((s, ticks)) = before {
            if server_ticks - ticks > BUSY_SHARE * TICKS_PER_SECOND * (this_second - s) as f64 {
                quiet = 0;
                not_before = this_second + RETRY_GAP;
                continue;
            }
        }
        quiet += 1;
        if quiet < QUIET_PASSES {
            continue;
        }
        if seconds - elapsed < MIN_REMAINING {
            return Outcome::Done;
        }
        let status = host.start_of_file(&format!("{}/status", sleeper.pid));
        let ignored = status.lines().find_map(|l| {
            let rest = l.strip_prefix("SigIgn:")?;
            let hex = rest.trim_start_matches(|c: char| c.is_whitespace());
            (!hex.is_empty() && hex.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f'))).then(|| u64::from_str_radix(hex, 16).ok()).flatten()
        });
        match ignored {
            Some(mask) if mask & SIGPIPE_BIT == 0 => {}
            _ => return Outcome::Left("cannot_be_ended"),
        }
        match look(host, sleeper.pid) {
            Look::Proc(now) if now.key() == sleeper.key() && running() => {}
            _ => return Outcome::Done,
        }
        if agents() {
            continue;
        }
        let had_agents = f.had_agents;
        let listens = !f.servers.is_empty();
        let note = (config.mode == Mode::End).then(|| {
            host.end_sleep(sleeper.pid);
            format!(
                "[The sleep ended early, after {} s of {} s, because {}.{}]",
                round(elapsed),
                round(seconds),
                if had_agents {
                    "the agents and any background programs that ran beside it have ended"
                } else {
                    "the background programs that ran beside it have exited"
                },
                if listens { " Programs that listen on a port, and the scripts that started them, were not waited for and may still run." } else { "" }
            )
        });
        return Outcome::Ended { note, waited_ms: (elapsed * 1000.0).round() as u64, count };
    }
    Outcome::Left("looks_used_up")
}

fn round(v: f64) -> i64 {
    (v + 0.5).floor() as i64
}

#[cfg(target_os = "linux")]
pub struct LinuxHost {
    pub pid: u32,
}

#[cfg(target_os = "linux")]
impl Host for LinuxHost {
    fn own_pid(&self) -> u32 {
        self.pid
    }
    fn pids(&self) -> Vec<u32> {
        std::fs::read_dir("/proc")
            .map(|d| d.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok()).collect())
            .unwrap_or_default()
    }
    fn stat(&self, pid: u32) -> Stat {
        match std::fs::read(format!("/proc/{pid}/stat")) {
            Ok(bytes) => Stat::Text(String::from_utf8_lossy(&bytes).into_owned()),
            Err(e) if matches!(crate::platform::errno(&e), Some(libc::ENOENT) | Some(libc::ESRCH)) => Stat::Gone,
            Err(_) => Stat::Unreadable,
        }
    }
    fn start_of_file(&self, rel: &str) -> String {
        use std::io::Read;
        let Ok(file) = std::fs::File::open(format!("/proc/{rel}")) else { return String::new() };
        let mut buf = Vec::new();
        if file.take(262_144).read_to_end(&mut buf).is_err() {
            return String::new();
        }
        buf.iter().map(|&b| b as char).collect()
    }
    fn descriptor_links(&self, pid: u32) -> Option<Vec<String>> {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let size: usize = status.lines().find_map(|l| l.strip_prefix("FDSize:")?.trim().parse().ok())?;
        if size > 1024 {
            return None;
        }
        match std::fs::read_dir(format!("/proc/{pid}/fd")) {
            Ok(dir) => {
                let names: Vec<_> = dir.filter_map(|e| e.ok()).collect();
                if names.len() > 1024 {
                    return None;
                }
                Some(names.iter().map(|e| std::fs::read_link(e.path()).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default()).collect())
            }
            Err(e) if matches!(crate::platform::errno(&e), Some(libc::ENOENT) | Some(libc::ESRCH)) => Some(Vec::new()),
            Err(_) => None,
        }
    }
    fn uptime_seconds(&self) -> f64 {
        std::fs::read_to_string("/proc/uptime").ok().and_then(|s| s.split(' ').next()?.parse().ok()).unwrap_or(0.0)
    }
    fn wait_a_second(&self) {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    fn end_sleep(&self, pid: u32) {
        unsafe {
            libc::kill(pid as i32, libc::SIGPIPE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    #[test]
    fn meta_is_the_exact_shape() {
        let ok = serde_json::json!({"anthropic/sleepWatch": {"v": 2, "mode": "end", "agents_run": true}});
        assert_eq!(config_from_meta(Some(&ok)), Some(Config { mode: Mode::End, agents_run: true }));
        let count = serde_json::json!({"anthropic/sleepWatch": {"v": 2, "mode": "count"}, "other": 1});
        assert_eq!(config_from_meta(Some(&count)), Some(Config { mode: Mode::Count, agents_run: false }));
        for bad in [
            serde_json::json!({"anthropic/sleepWatch": {"v": 1, "mode": "end"}}),
            serde_json::json!({"anthropic/sleepWatch": {"v": 2, "mode": "stop"}}),
            serde_json::json!({"anthropic/sleepWatch": {"v": 2, "mode": "end", "agents_run": false}}),
            serde_json::json!({}),
        ] {
            assert_eq!(config_from_meta(Some(&bad)), None, "{bad}");
        }
    }

    #[test]
    fn finds_only_long_standalone_sleeps() {
        assert_eq!(find("sleep 30").map(|f| (f.start, f.end, f.argument)), Some((0, 8, "30".into())));
        assert_eq!(find("echo hi; sleep 2m").map(|f| f.argument), Some("2m".into()));
        assert!(find("sleep 10").is_none(), "under 20 s");
        assert!(find("make && sleep 30").is_none(), "make is not a plain command");
        assert!(find("sleep 30 | cat").is_none());
        assert!(find("sleep 30 & echo x").is_none());
        assert!(find(&format!("{MARKER}=1 sleep 30")).is_none());
        assert!(find("if true; then sleep 30; fi").is_none());
        assert_eq!(sleeps("sleep 1.5h;")[0].seconds, 5400.0);
    }

    #[test]
    fn marking_swallows_the_sigpipe_end_only() {
        let f = find("echo a; sleep 30; echo b").unwrap();
        assert_eq!(
            mark("echo a; sleep 30; echo b", &f),
            "echo a; { CLAUDE_CODE_WATCHED_SLEEP=1 sleep 30 || ( case $? in 141) ;; *) \\builtin exit \"$?\";; esac ); }; echo b"
        );
    }

    #[test]
    fn stat_lines_parse_like_the_reference() {
        let line = "42 (my (cmd) x) S 7 7 7 0 -1 4194560 100 0 0 0 11 12 13 14 20 0 1 0 5000 1000 100 18446744073709551615";
        let f = stat_fields(line).unwrap();
        assert_eq!((f.ppid, f.session, f.starttime, f.own, f.children), (7, 7, 5000.0, 23.0, 27.0));
        assert_eq!(comm_of(line).as_deref(), Some("my (cmd) x"));
        assert_eq!(state_of(line), Some("S"));
        assert!(stat_fields("1 (a) S 1").is_none());
    }

    #[test]
    fn listening_reads_only_listen_rows() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n   0: 0100007F:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 555 1 0 100 0\n   1: 0100007F:1F91 0100007F:C350 01 00000000:00000000 00:00000000 00000000  1000        0 556 1 0 100 0\n";
        assert_eq!(listening(table), vec![(8080, "555".to_string())]);
    }

    struct Fake {
        procs: RefCell<Vec<(u32, String)>>,
        files: HashMap<String, String>,
        uptime: Cell<f64>,
        ended: RefCell<Vec<u32>>,
        waits: Cell<u32>,
        die_after: Cell<Option<u32>>,
        links: HashMap<u32, Vec<String>>,
    }

    fn stat(pid: u32, comm: &str, ppid: u32, session: u32, start: u64, ticks: u64) -> String {
        format!("{pid} ({comm}) S {ppid} {session} {session} 0 -1 0 0 0 0 0 {ticks} 0 0 0 20 0 1 0 {start} 0 0 0")
    }

    impl Host for Fake {
        fn own_pid(&self) -> u32 {
            100
        }
        fn pids(&self) -> Vec<u32> {
            self.procs.borrow().iter().map(|(p, _)| *p).collect()
        }
        fn stat(&self, pid: u32) -> Stat {
            self.procs.borrow().iter().find(|(p, _)| *p == pid).map_or(Stat::Gone, |(_, s)| Stat::Text(s.clone()))
        }
        fn start_of_file(&self, rel: &str) -> String {
            self.files.get(rel).cloned().unwrap_or_default()
        }
        fn descriptor_links(&self, pid: u32) -> Option<Vec<String>> {
            self.links.get(&pid).cloned()
        }
        fn uptime_seconds(&self) -> f64 {
            self.uptime.get()
        }
        fn wait_a_second(&self) {
            self.waits.set(self.waits.get() + 1);
            self.uptime.set(self.uptime.get() + 1.0);
            if let Some(n) = self.die_after.get() {
                if self.waits.get() >= n {
                    self.procs.borrow_mut().retain(|(p, _)| *p != 300);
                }
            }
        }
        fn end_sleep(&self, pid: u32) {
            self.ended.borrow_mut().push(pid);
        }
    }

    fn fake(helper: bool, die_after: Option<u32>) -> Fake {
        let mut procs = vec![
            (100, stat(100, "claude", 1, 100, 10, 0)),
            (200, stat(200, "bash", 100, 200, 1000, 0)),
            (250, stat(250, "sleep", 200, 200, 1000, 0)),
        ];
        if helper {
            procs.push((300, stat(300, "worker", 200, 300, 1001, 5)));
        }
        let mut files = HashMap::new();
        files.insert("250/cmdline".to_string(), "sleep\u{0}60\u{0}".to_string());
        files.insert("250/environ".to_string(), format!("A=b\u{0}{MARKER_ENV}\u{0}"));
        files.insert("250/status".to_string(), "Name:\tsleep\nSigIgn:\t0000000000000000\n".to_string());
        Fake { procs: RefCell::new(procs), files, uptime: Cell::new(20.0), ended: RefCell::new(vec![]), waits: Cell::new(0), die_after: Cell::new(die_after), links: HashMap::new() }
    }

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        TURN.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn ends_a_sleep_once_what_ran_beside_it_has_exited() {
        let _turn = serial();
        let host = fake(true, Some(6));
        let outcome = watch(&host, 200, &|| true, 60.0, "60", Config { mode: Mode::End, agents_run: false }, &|| vec![], &|| true);
        match outcome {
            Outcome::Ended { note: Some(note), count, .. } => {
                assert_eq!(count, 1);
                assert!(note.starts_with("[The sleep ended early, after "), "{note}");
                assert!(note.ends_with("because the background programs that ran beside it have exited.]"), "{note}");
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(*host.ended.borrow(), vec![250]);
    }

    #[test]
    fn count_mode_never_ends_the_sleep() {
        let _turn = serial();
        let host = fake(true, Some(6));
        let outcome = watch(&host, 200, &|| true, 60.0, "60", Config { mode: Mode::Count, agents_run: false }, &|| vec![], &|| true);
        assert!(matches!(outcome, Outcome::Ended { note: None, .. }), "{outcome:?}");
        assert!(host.ended.borrow().is_empty());
    }

    #[test]
    fn a_sleep_with_nothing_beside_it_is_left_alone() {
        let _turn = serial();
        let host = fake(false, None);
        assert_eq!(watch(&host, 200, &|| true, 60.0, "60", Config { mode: Mode::End, agents_run: false }, &|| vec![], &|| true), Outcome::Done);
        assert!(host.ended.borrow().is_empty());
    }

    #[test]
    fn a_sleep_that_ignores_sigpipe_cannot_be_ended() {
        let _turn = serial();
        let host = fake(true, Some(6));
        let mut host = host;
        host.files.insert("250/status".to_string(), "SigIgn:\t0000000000001000\n".to_string());
        assert_eq!(watch(&host, 200, &|| true, 60.0, "60", Config { mode: Mode::End, agents_run: false }, &|| vec![], &|| true), Outcome::Left("cannot_be_ended"));
    }

    #[test]
    fn an_unmarked_sleep_is_not_adopted_in_end_mode() {
        let _turn = serial();
        let mut host = fake(true, Some(6));
        host.files.insert("250/environ".to_string(), "A=b\u{0}".to_string());
        let outcome = watch(&host, 200, &|| true, 60.0, "60", Config { mode: Mode::End, agents_run: false }, &|| vec![], &|| true);
        assert_eq!(outcome, Outcome::Left("looks_used_up"));
    }
}
