use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::Value;

pub const CHECKERS: [&str; 3] = ["aspell", "hunspell", "ispell"];
const BANNER_TIMEOUT: Duration = Duration::from_millis(3000);
const RESPONSE_TIMEOUT: Duration = Duration::from_millis(15_000);
const RESTART_AFTER: Duration = Duration::from_millis(1000);
const RESTARTS: u32 = 1;
const TIMEOUTS: u32 = 3;
const MAX_WORD: usize = 128;
const CLEAN_ANSWERS: u32 = 20;
const MAX_BATCH_BYTES: usize = 4096;
const MAX_LINE: usize = 65_536;
const MAX_VERDICTS: usize = 10_000;
const QUOTE: usize = 80;
pub const DEBOUNCE: Duration = Duration::from_millis(250);
pub const PRIORITY: u8 = 2;

static LANGUAGE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_.,-]{0,63}$").expect("valid pattern"));

pub fn plain_language(language: &str) -> bool {
    LANGUAGE.is_match(language)
}

pub fn checker_args(checker: &str, language: Option<&str>) -> Vec<String> {
    let language = language.filter(|language| plain_language(language));
    let mut args: Vec<String> = match checker {
        "aspell" => vec!["-a".into(), "--encoding=utf-8".into(), "--sug-mode=ultra".into()],
        "hunspell" => vec!["-a".into(), "-i".into(), "utf-8".into()],
        _ => vec!["-a".into()],
    };
    if let Some(language) = language {
        match checker {
            "aspell" => args.push(format!("--lang={language}")),
            _ => args.extend(["-d".to_string(), language.to_string()]),
        }
    }
    args
}

pub fn banner_backend(line: &str) -> Option<&'static str> {
    if !line.starts_with("@(#) International Ispell") {
        return None;
    }
    let lower = line.to_lowercase();
    Some(if lower.contains("but really aspell") {
        "aspell"
    } else if lower.contains("but really hunspell") {
        "hunspell"
    } else {
        "ispell"
    })
}

fn batch_size(backend: &str) -> usize {
    if backend == "hunspell" { 16 } else { 256 }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Answer {
    End,
    Correct,
    Misspelled(String),
    Unrecognized,
}

static NEAR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[&?] (\S+) \d+ \d+:").expect("valid pattern"));
static NONE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^# (\S+) \d+").expect("valid pattern"));

pub fn parse_answer(line: &str) -> Answer {
    match line.chars().next() {
        None => Answer::End,
        Some('*' | '+' | '-') => Answer::Correct,
        Some('&' | '?') => NEAR.captures(line).map_or(Answer::Unrecognized, |caps| Answer::Misspelled(caps[1].to_string())),
        Some('#') => NONE.captures(line).map_or(Answer::Unrecognized, |caps| Answer::Misspelled(caps[1].to_string())),
        Some(_) => Answer::Unrecognized,
    }
}

fn quote(text: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if super::js_len(&out) + ch.len_utf16() > max {
            break;
        }
        out.push(ch);
    }
    out
}

fn log(message: &str) {
    crate::skills::debug_log_line(&format!("[spellcheck] {message}"));
}

fn warn(message: &str) {
    crate::skills::debug_log_at("WARN", &format!("[spellcheck] {message}"));
}

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\p{L}[\p{L}\p{M}]*(?:['\u{2019}][\p{L}\p{M}]+)*").expect("valid pattern"));
const EDGE: &str = r#"[\s.,;:!?"'\u{2018}\u{2019}\u{201c}\u{201d}\u{ab}\u{bb}()\[\]{}<>\u{2014}\u{2013}\u{2026}*_~-]"#;
static EDGES: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!("^{EDGE}+|{EDGE}+$")).expect("valid pattern"));
static OPENERS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"^["'\u{2018}\u{2019}\u{201c}\u{201d}\u{ab}\u{bb}(\[{*_~]+"#).expect("valid pattern"));
static CODEISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[0-9_/\\@#=<>{}\[\]()|~^$%*+:;`]|\.\p{L}").expect("valid pattern"));
static FLAGISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:-|\.\p{L}|</?\p{L}[^<>]*>)").expect("valid pattern"));
static UNSPACED: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"[\p{Han}\p{Hiragana}\p{Katakana}\p{Hangul}\p{Thai}\p{Lao}\p{Khmer}\p{Myanmar}]").expect("valid pattern")
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Word {
    pub word: String,
    pub start: usize,
    pub end: usize,
}

fn code_spans(text: &str) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut spans = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'`' {
            at += 1;
            continue;
        }
        let run = bytes[at..].iter().take_while(|byte| **byte == b'`').count();
        if run >= 2 {
            let fence = &text[at..at + run];
            let after = at + run;
            let end = text[after..].find(fence).map_or(text.len(), |found| after + found + run);
            spans.push((at, end));
            at = end;
        } else {
            let after = at + 1;
            let end = text[after..].find(['`', '\n']).map_or(text.len(), |found| after + found + 1);
            spans.push((at, end));
            at = end;
        }
    }
    spans
}

pub fn words(text: &str) -> Vec<Word> {
    let spans = code_spans(text);
    let mut out = Vec::new();
    let mut token_end = 0usize;
    let mut token_ok = false;
    let mut span = 0;
    for found in WORD.find_iter(text) {
        let (start, end) = (found.start(), found.end());
        let word = found.as_str();
        while span < spans.len() && spans[span].1 <= start {
            span += 1;
        }
        if span < spans.len() && spans[span].0 < end {
            continue;
        }
        let length = super::js_len(word);
        if !(2..=64).contains(&length) {
            continue;
        }
        let mut chars = word.chars();
        let first = chars.next().map_or(0, char::len_utf8);
        let tail = &word[first..];
        if tail != tail.to_lowercase() {
            continue;
        }
        if UNSPACED.is_match(word) {
            continue;
        }
        if start >= token_end {
            let token_start = text[..start].rfind(char::is_whitespace).map_or(0, |found| found + text[found..].chars().next().map_or(1, char::len_utf8));
            token_end = text[end..].find(char::is_whitespace).map_or(text.len(), |found| end + found);
            let token = &text[token_start..token_end];
            let opened = OPENERS.replace(token, "");
            let trimmed = EDGES.replace_all(token, "");
            token_ok = !FLAGISH.is_match(&opened) && !CODEISH.is_match(&trimmed);
        }
        if !token_ok {
            continue;
        }
        out.push(Word { word: word.to_string(), start, end });
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    pub checker: String,
    pub language: Option<String>,
    pub color: String,
}

fn checker_choice(value: Option<&str>) -> String {
    match value {
        None | Some("auto") => "auto".to_string(),
        Some(name) if CHECKERS.contains(&name) => name.to_string(),
        Some(name) => {
            log(&format!("unknown spellcheck.checker \"{name}\"; looking for {} instead", CHECKERS.join(", ")));
            "auto".to_string()
        }
    }
}

fn color_choice(value: Option<&str>, known: &dyn Fn(&str) -> bool) -> String {
    let Some(value) = value else { return "error".to_string() };
    // `trim().replace(/\s+(?=[^()]*\))/g, "")`: a blank goes when the next
    // parenthesis after it closes one (`rgb(1, 2, 3)`).
    let trimmed: Vec<char> = value.trim().chars().collect();
    let compact: String = trimmed
        .iter()
        .enumerate()
        .filter(|(at, ch)| !(ch.is_whitespace() && trimmed[at + 1..].iter().find(|next| matches!(**next, '(' | ')')) == Some(&')')))
        .map(|(_, ch)| *ch)
        .collect();
    let ansi = format!("ansi:{compact}");
    if known(&ansi) {
        return ansi;
    }
    if known(&compact) {
        return compact;
    }
    log(&format!("ignoring unrecognized spellcheck.color \"{value}\"; using the theme's error color"));
    "error".to_string()
}

static NOTED: std::sync::Mutex<Option<HashSet<String>>> = std::sync::Mutex::new(None);

fn note_once(message: String) {
    let mut noted = NOTED.lock().unwrap_or_else(|poison| poison.into_inner());
    if noted.get_or_insert_with(HashSet::new).insert(message.clone()) {
        log(&message);
    }
}

fn source_name(source: &str) -> &'static str {
    match source {
        "userSettings" => "user settings",
        "projectSettings" => "shared project settings",
        "localSettings" => "project local settings",
        "flagSettings" => "command line arguments",
        "policySettings" => "enterprise managed settings",
        _ => "settings",
    }
}

pub fn settings(sources: &[(String, Value)], known_color: &dyn Fn(&str) -> bool) -> Option<Settings> {
    let has = |name: &str| sources.iter().any(|(source, settings)| source == name && settings.get("spellcheck").is_some());
    if has("projectSettings") || has("localSettings") {
        note_once("a spellcheck block in project or local settings is ignored, whatever else is configured; set it in your user settings (~/.claude/settings.json) instead".to_string());
    }
    let (source, block) = ["policySettings", "flagSettings", "userSettings"]
        .iter()
        .filter(|name| **name != "userSettings" || crate::config::setting_source_enabled(name))
        .find_map(|name| {
            let (source, settings) = sources.iter().find(|(source, _)| source == name)?;
            Some((source.clone(), settings.get("spellcheck")?.clone()))
        })?;
    if block.get("enabled").and_then(Value::as_bool) != Some(true) {
        if block.get("enabled").is_none() {
            note_once(format!(
                "the spellcheck block in {} applies (as a whole, over any lower tier) and has no usable \"enabled\": true, so spell checking is off",
                source_name(&source)
            ));
        }
        return None;
    }
    let text = |key: &str| block.get(key).and_then(Value::as_str).map(str::trim).filter(|value| !value.is_empty()).map(str::to_string);
    let language = text("language").filter(|language| {
        let plain = plain_language(language);
        if !plain {
            log(&format!("ignoring spellcheck.language \"{language}\": not a plain dictionary name"));
        }
        plain
    });
    Some(Settings {
        checker: checker_choice(text("checker").as_deref()),
        language,
        color: color_choice(block.get("color").and_then(Value::as_str), known_color),
    })
}

enum Line {
    Out(String),
    Err(String),
}

fn signal_name(signal: i32) -> String {
    match signal {
        1 => "SIGHUP".into(),
        2 => "SIGINT".into(),
        3 => "SIGQUIT".into(),
        6 => "SIGABRT".into(),
        9 => "SIGKILL".into(),
        11 => "SIGSEGV".into(),
        13 => "SIGPIPE".into(),
        15 => "SIGTERM".into(),
        other => format!("SIG{other}"),
    }
}

enum Status {
    Idle,
    Starting,
    Ready { backend: &'static str },
    Unavailable,
}

struct Process {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Line>,
}

pub struct Checker {
    checker: String,
    language: Option<String>,
    status: Status,
    process: Option<Process>,
    restarts: u32,
    timeouts: u32,
    clean_answers: u32,
    restart_at: Option<Instant>,
    ever_ready: bool,
    last_stderr: String,
    verdicts: HashMap<String, bool>,
    wanted: VecDeque<String>,
    wanted_set: HashSet<String>,
    in_flight: Option<HashSet<String>>,
    misspelled: HashSet<String>,
    deadline: Option<(Instant, &'static str)>,
    disposed: bool,
}

fn reader<R: std::io::Read + Send + 'static>(stream: R, sender: Sender<Line>, stderr: bool) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let text = line.strip_suffix('\n').unwrap_or(&line);
                    let text = text.strip_suffix('\r').unwrap_or(text).to_string();
                    let message = if stderr { Line::Err(text) } else { Line::Out(text) };
                    if sender.send(message).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

impl Checker {
    pub fn new(settings: &Settings) -> Checker {
        Checker {
            checker: settings.checker.clone(),
            language: settings.language.clone(),
            status: Status::Idle,
            process: None,
            restarts: 0,
            timeouts: 0,
            clean_answers: 0,
            restart_at: None,
            ever_ready: false,
            last_stderr: String::new(),
            verdicts: HashMap::new(),
            wanted: VecDeque::new(),
            wanted_set: HashSet::new(),
            in_flight: None,
            misspelled: HashSet::new(),
            deadline: None,
            disposed: false,
        }
    }

    pub fn serves(&self, settings: &Settings) -> bool {
        self.checker == settings.checker && self.language == settings.language
    }

    pub fn is_misspelled(&self, word: &str) -> Option<bool> {
        self.verdicts.get(word).copied()
    }

    pub fn request<'a>(&mut self, words: impl IntoIterator<Item = &'a str>) {
        if self.disposed || matches!(self.status, Status::Unavailable) {
            return;
        }
        for word in words {
            let asked = self.in_flight.as_ref().is_some_and(|flight| flight.contains(word));
            if self.verdicts.contains_key(word)
                || asked
                || word.is_empty()
                || super::js_len(word) > MAX_WORD
                || word.chars().any(|ch| ch.is_whitespace() || ch.is_control())
            {
                continue;
            }
            if self.wanted_set.insert(word.to_string()) {
                self.wanted.push_back(word.to_string());
            }
        }
        self.pump();
    }

    fn resolve(&self) -> Option<(String, Vec<String>)> {
        if let Some(language) = self.language.as_deref().filter(|language| !plain_language(language)) {
            log(&format!("ignoring language \"{language}\" (not a plain dictionary name); the checker's default dictionary applies"));
        }
        let candidates: Vec<&str> = if self.checker != "auto" && CHECKERS.contains(&self.checker.as_str()) {
            vec![self.checker.as_str()]
        } else {
            CHECKERS.to_vec()
        };
        for name in &candidates {
            if let Some(path) = super::which(name) {
                return Some((path, checker_args(name, self.language.as_deref())));
            }
        }
        log(&format!("no checker found on PATH (looked for {}); spell checking stays off", candidates.join(", ")));
        None
    }

    fn start(&mut self) {
        let Some((command, args)) = self.resolve() else {
            self.status = Status::Unavailable;
            self.wanted.clear();
            self.wanted_set.clear();
            return;
        };
        log(&format!("starting {command} {}", args.join(" ")));
        let home = crate::platform::home_dir().unwrap_or_default();
        let spawned = crate::platform::command(&command)
            .args(&args)
            .current_dir(home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(error) => {
                self.status = Status::Idle;
                self.fail(format!("spawn failed: {error}"));
                return;
            }
        };
        let (sender, lines) = channel();
        if let Some(stdout) = child.stdout.take() {
            reader(stdout, sender.clone(), false);
        }
        if let Some(stderr) = child.stderr.take() {
            reader(stderr, sender.clone(), true);
        }
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            self.fail("stdin error: no pipe".to_string());
            return;
        };
        self.process = Some(Process { child, stdin, lines });
        self.status = Status::Starting;
        self.deadline = Some((Instant::now() + BANNER_TIMEOUT, "banner timeout"));
    }

    fn pump(&mut self) {
        if self.disposed || self.restart_at.is_some() || self.wanted.is_empty() || self.in_flight.is_some() {
            return;
        }
        let backend = match self.status {
            Status::Unavailable | Status::Starting => return,
            Status::Idle => {
                self.start();
                return;
            }
            Status::Ready { backend } => backend,
        };
        let limit = batch_size(backend);
        let mut batch = Vec::new();
        let mut bytes = 2;
        while let Some(word) = self.wanted.front() {
            let size = word.len() + 1;
            if batch.len() >= limit || bytes + size > MAX_BATCH_BYTES {
                break;
            }
            bytes += size;
            let word = self.wanted.pop_front().unwrap_or_default();
            self.wanted_set.remove(&word);
            batch.push(word);
        }
        let line = format!("^{}\n", batch.join(" "));
        self.in_flight = Some(batch.into_iter().collect());
        self.misspelled.clear();
        self.deadline = Some((Instant::now() + RESPONSE_TIMEOUT, "response timeout"));
        let written = self.process.as_mut().is_some_and(|process| process.stdin.write_all(line.as_bytes()).and_then(|()| process.stdin.flush()).is_ok());
        if !written {
            self.fail("stdin error: write failed".to_string());
        }
    }

    pub fn poll(&mut self) -> bool {
        if self.disposed {
            return false;
        }
        if self.restart_at.is_some_and(|at| Instant::now() >= at) {
            self.restart_at = None;
            self.pump();
        }
        let exited = self.process.as_mut().and_then(|process| process.child.try_wait().ok().flatten());
        let mut changed = false;
        loop {
            let Some(next) = self.process.as_ref().and_then(|process| process.lines.try_recv().ok()) else { break };
            match next {
                Line::Err(text) => {
                    let text = text.trim();
                    if !text.is_empty() {
                        self.last_stderr = quote(text, 200);
                        log(&format!("stderr: {}", self.last_stderr));
                    }
                }
                Line::Out(line) => {
                    if line.len() > MAX_LINE {
                        self.fail("output line too long".to_string());
                        return changed;
                    }
                    changed |= self.handle(&line);
                    if !matches!(self.status, Status::Starting | Status::Ready { .. }) {
                        return changed;
                    }
                }
            }
        }
        if let Some(status) = exited.filter(|_| self.process.is_some()) {
            #[cfg(unix)]
            let signal = std::os::unix::process::ExitStatusExt::signal(&status);
            #[cfg(not(unix))]
            let signal: Option<i32> = None;
            let detail = if self.ever_ready {
                String::new()
            } else {
                format!(
                    "; last stderr: {} (a missing dictionary usually means spellcheck.language needs setting)",
                    if self.last_stderr.is_empty() { "none" } else { &self.last_stderr }
                )
            };
            let code = status.code().map_or("null".to_string(), |code| code.to_string());
            let signal = signal.map_or("null".to_string(), signal_name);
            self.fail(format!("checker exited (code {code}, signal {signal}){detail}"));
            return changed;
        }
        if let Some((at, reason)) = self.deadline {
            if Instant::now() >= at {
                changed |= self.timed_out(reason);
            }
        }
        if matches!(self.status, Status::Ready { .. }) && self.in_flight.is_none() {
            self.pump();
        }
        changed
    }

    fn handle(&mut self, line: &str) -> bool {
        if let Status::Starting = self.status {
            let Some(backend) = banner_backend(line) else {
                self.fail(format!("unexpected banner: {}", quote(line, QUOTE)));
                return false;
            };
            self.deadline = None;
            self.status = Status::Ready { backend };
            if let Some(process) = self.process.as_mut() {
                let _ = process.stdin.write_all(b"!\n").and_then(|()| process.stdin.flush());
            }
            self.ever_ready = true;
            log(&format!("{backend} ready"));
            return false;
        }
        if self.in_flight.is_none() {
            self.fail(format!("unexpected output: {}", quote(line, QUOTE)));
            return false;
        }
        match parse_answer(line) {
            Answer::Correct => false,
            Answer::Misspelled(word) => {
                self.misspelled.insert(word);
                false
            }
            Answer::Unrecognized => {
                self.fail(format!("unrecognized output: {}", quote(line, QUOTE)));
                false
            }
            Answer::End => {
                self.deadline = None;
                let batch = self.in_flight.take().unwrap_or_default();
                let misspelled = std::mem::take(&mut self.misspelled);
                self.record(batch, &misspelled);
                self.clean_answers += 1;
                if self.clean_answers >= CLEAN_ANSWERS {
                    self.clean_answers = 0;
                    self.restarts = 0;
                    self.timeouts = 0;
                }
                true
            }
        }
    }

    fn record(&mut self, batch: HashSet<String>, misspelled: &HashSet<String>) {
        if self.verdicts.len() + batch.len() > MAX_VERDICTS {
            let drop = self.verdicts.len().div_ceil(2);
            let doomed: Vec<String> = self.verdicts.keys().take(drop).cloned().collect();
            for word in doomed {
                self.verdicts.remove(&word);
            }
        }
        for word in batch {
            let wrong = misspelled.contains(&word);
            self.verdicts.insert(word, wrong);
        }
    }

    fn timed_out(&mut self, reason: &'static str) -> bool {
        if !matches!(self.status, Status::Ready { .. }) || self.in_flight.is_none() {
            self.fail(reason.to_string());
            return false;
        }
        self.timeouts += 1;
        self.clean_answers = 0;
        let batch = self.in_flight.take().unwrap_or_default();
        warn(&format!("no answer for {} words within {}ms; skipping them ({}/{TIMEOUTS})", batch.len(), RESPONSE_TIMEOUT.as_millis(), self.timeouts));
        let misspelled = std::mem::take(&mut self.misspelled);
        self.record(batch, &misspelled);
        if self.timeouts >= TIMEOUTS {
            self.give_up(reason);
            return true;
        }
        self.stop();
        self.pump();
        true
    }

    fn stop(&mut self) {
        self.deadline = None;
        self.restart_at = None;
        self.status = Status::Idle;
        if let Some(batch) = self.in_flight.take() {
            for word in batch {
                if self.wanted_set.insert(word.clone()) {
                    self.wanted.push_back(word);
                }
            }
            self.misspelled.clear();
        }
        if let Some(mut process) = self.process.take() {
            drop(process.stdin);
            if process.child.try_wait().ok().flatten().is_none() {
                let _ = process.child.kill();
            }
            let _ = process.child.wait();
        }
    }

    fn fail(&mut self, reason: String) {
        if self.disposed || matches!(self.status, Status::Unavailable) {
            return;
        }
        self.stop();
        self.clean_answers = 0;
        if self.restarts < RESTARTS {
            self.restarts += 1;
            warn(&format!("{reason}; restarting once"));
            self.restart_at = Some(Instant::now() + RESTART_AFTER);
            return;
        }
        self.give_up(&reason);
    }

    fn give_up(&mut self, reason: &str) {
        warn(&format!("{reason}; spell checking is off for this session"));
        self.stop();
        self.status = Status::Unavailable;
        self.wanted.clear();
        self.wanted_set.clear();
    }

    pub fn dispose(&mut self) {
        if self.disposed {
            return;
        }
        self.disposed = true;
        self.stop();
        self.wanted.clear();
        self.wanted_set.clear();
    }
}

impl Drop for Checker {
    fn drop(&mut self) {
        self.dispose();
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Underline {
    pub start: usize,
    pub end: usize,
    pub color: String,
}

#[derive(Default)]
pub struct Composer {
    checker: Option<Checker>,
    color: String,
    pending: Option<(String, Instant)>,
}

fn being_typed(text: &str, word: &Word, cursor: usize) -> bool {
    cursor >= word.end && text.get(word.end..cursor).is_some_and(|between| between.chars().all(|ch| ch == '\'' || ch == '\u{2019}'))
}

impl Composer {
    pub fn configure(&mut self, settings: Option<&Settings>) {
        match settings {
            Some(settings) => {
                self.color = settings.color.clone();
                if !self.checker.as_ref().is_some_and(|checker| checker.serves(settings)) {
                    self.checker = Some(Checker::new(settings));
                }
            }
            None => {
                self.checker = None;
                self.pending = None;
            }
        }
    }

    pub fn underlines(&mut self, text: &str, cursor: usize, active: bool, placeholders: &[(usize, usize)]) -> Vec<Underline> {
        let Some(checker) = self.checker.as_mut() else { return Vec::new() };
        checker.poll();
        if !active {
            return Vec::new();
        }
        let found: Vec<Word> = words(text)
            .into_iter()
            .filter(|word| !placeholders.iter().any(|(start, end)| word.start < *end && word.end > *start))
            .collect();
        let unknown: Vec<&str> = found
            .iter()
            .filter(|word| !being_typed(text, word, cursor) && checker.is_misspelled(&word.word).is_none())
            .map(|word| word.word.as_str())
            .collect();
        let key = unknown.join("\n");
        if key.is_empty() {
            self.pending = None;
        } else if self.pending.as_ref().is_none_or(|(pending, _)| *pending != key) {
            self.pending = Some((key, Instant::now()));
        } else if self.pending.as_ref().is_some_and(|(_, at)| at.elapsed() >= DEBOUNCE) {
            if let Some((key, _)) = self.pending.take() {
                checker.request(key.split('\n'));
            }
        }
        found
            .iter()
            .filter(|word| !being_typed(text, word, cursor) && checker.is_misspelled(&word.word) == Some(true))
            .map(|word| Underline { start: word.start, end: word.end, color: self.color.clone() })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_skip_code_paths_and_capitals() {
        let found: Vec<String> = words("teh `codde` quick-ish path/to/fiel URLs ok Hello e.g. naïve").into_iter().map(|w| w.word).collect();
        assert_eq!(found, ["teh", "quick", "ish", "ok", "Hello", "naïve"]);
        assert!(words("```\nmispeled\n```").is_empty());
        assert!(words("--flagg").is_empty());
    }

    #[test]
    fn the_pipe_protocol_reads_like_ispell() {
        assert_eq!(banner_backend("@(#) International Ispell Version 3.1.20 (but really Aspell 0.60.8)"), Some("aspell"));
        assert_eq!(banner_backend("hello"), None);
        assert_eq!(parse_answer("& teh 4 0: the, tea"), Answer::Misspelled("teh".into()));
        assert_eq!(parse_answer("# zzxq 0"), Answer::Misspelled("zzxq".into()));
        assert_eq!(parse_answer("*"), Answer::Correct);
        assert_eq!(parse_answer(""), Answer::End);
        assert_eq!(checker_args("hunspell", Some("en_US")), ["-a", "-i", "utf-8", "-d", "en_US"]);
        assert_eq!(checker_args("aspell", Some("bad lang")), ["-a", "--encoding=utf-8", "--sug-mode=ultra"]);
    }
}
