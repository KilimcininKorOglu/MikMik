use crate::util::string_enum;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures_util::FutureExt;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::Span;
use serde_json::{json, Value};
use tokio::task::JoinHandle;

use super::App;

const SLOW: Duration = Duration::from_millis(4000);
const IDLE_STOP: Duration = Duration::from_millis(3_600_000);
const REFOCUS: Duration = Duration::from_millis(60_000);
const BAD_STREAK_LIMIT: u32 = 3;
const UNFOCUSED_FLOOR_MS: u64 = 300_000;
const REQUEST_TIMEOUT: Duration = Duration::from_millis(5000);
const REVIEW_EVERY_MS: u128 = 300_000;
const BACKOFF_MS: u128 = 60_000;
const GLAB_TIMEOUT: Duration = Duration::from_millis(2500);
const GITHUB_API_VERSION: &str = "2022-11-28";
const MAX_MR_URL: usize = 2048;
const REVIEW_QUERY: &str = "query($o:String!,$r:String!,$n:Int!){repository(owner:$o,name:$r){pullRequest(number:$n){reviewDecision}}}";

string_enum! {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(super) enum ReviewState {
        Approved = "approved",
        ChangesRequested = "changes_requested",
        Pending = "pending",
        Draft = "draft",
    }
}

impl ReviewState {
    fn github(draft: bool, decision: &str) -> Self {
        if draft {
            return ReviewState::Draft;
        }
        match decision {
            "APPROVED" => ReviewState::Approved,
            "CHANGES_REQUESTED" => ReviewState::ChangesRequested,
            _ => ReviewState::Pending,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Forge {
    GitHub,
    GitLab,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) struct Pr {
    number: u64,
    url: String,
    review: Option<ReviewState>,
    forge: Forge,
}

impl Pr {
    pub(super) fn url(&self) -> &str {
        &self.url
    }

    pub(super) fn payload(&self) -> Value {
        let mut pr = json!({"number": self.number, "url": self.url});
        if let Some(review) = self.review {
            pr["review_state"] = json!(review.as_str());
        }
        if self.forge == Forge::GitLab {
            pr["kind"] = json!("mr");
        }
        pr
    }

    fn prefix(&self) -> &'static str {
        match self.forge {
            Forge::GitHub => "PR",
            Forge::GitLab => "MR",
        }
    }

    fn label(&self) -> String {
        match self.forge {
            Forge::GitHub => format!("#{}", self.number),
            Forge::GitLab => format!("!{}", self.number),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Unauthenticated {
    NeedsAuth,
    GhMissing,
}

impl Unauthenticated {
    fn hint(self) -> &'static str {
        match self {
            Unauthenticated::NeedsAuth => "gh auth login for PR status",
            Unauthenticated::GhMissing => "install gh for PR status",
        }
    }
}

enum Lookup {
    Absent,
    Found { pr: Pr, not_modified: bool },
    Unauthenticated(Unauthenticated),
    Failed,
}

#[derive(Clone)]
enum Token {
    Token(String),
    GhMissing,
    NoToken,
}

#[derive(Clone, PartialEq)]
struct OpenPr {
    number: u64,
    url: String,
    draft: bool,
}

struct Direct {
    branch: String,
    etag: Option<String>,
    pr: Option<OpenPr>,
    review_decision: String,
    last_review_fetch_ms: u128,
    redirected_list_url: Option<String>,
}

struct BaseRepo {
    for_origin: String,
    owner: String,
    repo: String,
}

#[derive(Default)]
struct Shared {
    disabled: bool,
    bad_streak: u32,
    not_modified_streak: u32,
    bumps: u64,
    direct: Option<Direct>,
    base_repo: Option<BaseRepo>,
    backoff_until_ms: u128,
    tokens: HashMap<String, Token>,
    glab_on_path: Option<bool>,
    unauthenticated_hosts: HashSet<String>,
    sandbox_seen: bool,
    checkout_by_project_root: HashMap<PathBuf, Option<String>>,
    folders_with_glab_config: HashSet<String>,
}

impl Shared {
    fn direct_for(&mut self, branch: &str) -> &mut Direct {
        if self.direct.as_ref().map_or(true, |direct| direct.branch != branch) {
            self.direct = Some(Direct {
                branch: branch.to_string(),
                etag: None,
                pr: None,
                review_decision: String::new(),
                last_review_fetch_ms: 0,
                redirected_list_url: None,
            });
        }
        self.direct.as_mut().expect("direct state set above")
    }

    fn back_off_from(&mut self, headers: &reqwest::header::HeaderMap) {
        let number = |name: &str| headers.get(name).and_then(|value| value.to_str().ok()).and_then(|value| value.trim().parse::<f64>().ok());
        let now = now_ms();
        self.backoff_until_ms = match (number("retry-after"), number("x-ratelimit-reset")) {
            (Some(after), _) if after.is_finite() && after > 0.0 => now + (after * 1000.0) as u128,
            (_, Some(reset)) if reset.is_finite() && reset > 0.0 => (reset * 1000.0) as u128,
            _ => now + BACKOFF_MS,
        };
    }
}

static SHARED: LazyLock<Mutex<Shared>> = LazyLock::new(Mutex::default);

fn shared() -> MutexGuard<'static, Shared> {
    SHARED.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis())
}

pub(crate) fn backing_off() -> bool {
    now_ms() < shared().backoff_until_ms
}

pub(crate) fn back_off_until(until: u128) {
    shared().backoff_until_ms = until;
}

pub(crate) fn note_bash(tool_use_id: &str, command: &str) {
    static NOTED: LazyLock<parking_lot::Mutex<std::collections::HashSet<String>>> =
        LazyLock::new(Default::default);
    if !bumps_pr_status(command) || !NOTED.lock().insert(tool_use_id.to_string()) {
        return;
    }
    let mut shared = shared();
    shared.not_modified_streak = 0;
    shared.bumps += 1;
}

fn bumps_pr_status(command: &str) -> bool {
    static PUSH: LazyLock<regex::Regex> = LazyLock::new(|| git_verb("push"));
    static CL_UPLOAD: LazyLock<regex::Regex> = LazyLock::new(|| git_verb(r"cl\s+upload"));
    static PR_ACTION: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\bgh\s+pr\s+(?:create|edit|merge|comment|close|reopen|ready)\b").expect("valid regex"));
    static MR_ACTION: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\bglab\s+mr\s+(?:create|update|merge|note|close|reopen)\b").expect("valid regex"));
    let unquoted = QUOTED.replace_all(command, "''");
    if PUSH.is_match(command) || PUSH.is_match(&unquoted) || CL_UPLOAD.is_match(&unquoted) {
        return true;
    }
    let acted = PR_ACTION.is_match(command) || MR_ACTION.is_match(command);
    acted || reviews_pr(command) || creates_pr_by_api(command, acted)
}

static QUOTED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r#""(?:[^"\\]|\\.)*"|'[^']*'"#).expect("valid regex"));

fn git_verb(verb: &str) -> regex::Regex {
    regex::Regex::new(&format!(r"\bgit(?:\s+-[cC]\s+\S+|\s+--[^\s=]+=\S+)*\s+{verb}\b")).expect("valid regex")
}

fn reviews_pr(command: &str) -> bool {
    static REVIEW: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\bgh\s+pr\s+review\b").expect("valid regex"));
    static COMMENTED: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?:^|\s)#").expect("valid regex"));
    let text = QUOTED.replace_all(command, " ");
    REVIEW.find_iter(&text).any(|found| {
        let line = text[..found.start()].rfind('\n').map_or(0, |at| at + 1);
        !COMMENTED.is_match(&text[line..found.start()])
    })
}

fn creates_pr_by_api(command: &str, acted: bool) -> bool {
    static CURL: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\bcurl\b").expect("valid regex"));
    static POST: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)-X\s*POST\b|--request\s*=?\s*POST\b|\s-d\s").expect("valid regex"));
    static COLLECTION: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r#"(?i)https?://[^\s'"]*/(?:pulls|pull-requests|merge[-_]requests)"#).expect("valid regex"));
    let curl = CURL.is_match(command)
        && POST.is_match(command)
        && COLLECTION.find_iter(command).any(|found| {
            let rest = &command[found.end()..];
            !(rest.starts_with('/') && rest[1..].starts_with(|ch: char| ch.is_ascii_digit()))
        });
    curl || !acted && gh_api_creates_pr(command)
}

fn gh_api_creates_pr(command: &str) -> bool {
    static GH_API: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"\bgh\s+api\b").expect("valid regex"));
    static PULLS: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?:^|\s)/?repos/[^\s/]+/[^\s/]+/pulls(?:\s|$)").expect("valid regex"));
    static METHOD: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?:^|\s)(?:-X|--method)(?:\s+|=)([A-Za-z]+)").expect("valid regex"));
    static FIELD: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?:^|\s)(?:-f|-F|--field|--raw-field)(?:\s|=)").expect("valid regex"));
    let text = QUOTED.replace_all(command, " ");
    let mut parts = GH_API.split(&text);
    parts.next();
    let Some(after) = parts.next() else { return false };
    let call = after.split(['&', '|', ';', '\n']).next().unwrap_or_default();
    if call.is_empty() || !PULLS.is_match(call) {
        return false;
    }
    match METHOD.captures(call) {
        Some(method) => method[1].eq_ignore_ascii_case("POST"),
        None => FIELD.is_match(call),
    }
}

fn interval(focused: bool, idle: Duration, misses: u32, not_modified: u32) -> Duration {
    let idle = idle.as_millis();
    let by_idle = if idle < 30_000 {
        90_000
    } else if idle < 300_000 {
        180_000
    } else if idle < 1_800_000 {
        600_000
    } else {
        1_800_000
    };
    let by_misses = match misses {
        0 => 90_000,
        1 => 300_000,
        2 => 900_000,
        _ => 1_800_000,
    };
    let by_unchanged = match not_modified {
        0 => 90_000,
        1 => 120_000,
        2 => 240_000,
        _ => 300_000,
    };
    Duration::from_millis(by_idle.max(by_misses).max(by_unchanged).max(if focused { 0 } else { UNFOCUSED_FLOOR_MS }))
}

#[derive(Clone, Copy, PartialEq)]
struct Inputs {
    loading: bool,
    enabled: bool,
    focused: bool,
}

struct Poller {
    pr: Option<Pr>,
    unauthenticated: Option<Unauthenticated>,
    updated: bool,
    inputs: Inputs,
    started: bool,
    timer: Option<Instant>,
    generation: u64,
    reschedule: bool,
    fetch: Option<(u64, Instant, JoinHandle<(Lookup, Duration)>)>,
    last_fetch: Option<Instant>,
    misses: u32,
    seen_interaction: Option<Instant>,
    interaction_mark: Instant,
    bumps: u64,
}

impl Poller {
    fn new() -> Self {
        Self {
            pr: None,
            unauthenticated: None,
            updated: false,
            inputs: Inputs { loading: false, enabled: false, focused: true },
            started: false,
            timer: None,
            generation: 0,
            reschedule: false,
            fetch: None,
            last_fetch: None,
            misses: 0,
            seen_interaction: None,
            interaction_mark: Instant::now(),
            bumps: 0,
        }
    }

    fn service(&mut self, inputs: Inputs, interaction: Instant, cwd: &Path) {
        let now = Instant::now();
        if !self.started {
            self.started = true;
            self.inputs = inputs;
            self.bumps = shared().bumps;
            self.schedule(now, interaction, cwd);
        } else {
            self.set_inputs(inputs, now);
            let (bumps, disabled) = {
                let shared = shared();
                (shared.bumps, shared.disabled)
            };
            if bumps != self.bumps {
                self.bumps = bumps;
                if !disabled {
                    self.misses = 0;
                    self.last_fetch = None;
                    self.reschedule = true;
                }
            }
            if std::mem::take(&mut self.reschedule) {
                self.schedule(now, interaction, cwd);
            }
        }
        if self.timer.is_some_and(|at| at <= now) {
            self.timer = None;
            self.run(now, interaction, cwd);
        }
        self.reap(interaction);
        if let Some(at) = self.timer {
            super::frame_clock::pass_at(at);
        }
    }

    fn set_inputs(&mut self, inputs: Inputs, now: Instant) {
        let previous = std::mem::replace(&mut self.inputs, inputs);
        if inputs.enabled && !previous.enabled {
            self.misses = 0;
            shared().not_modified_streak = 0;
        }
        if inputs.focused != previous.focused && self.refocused(now) || inputs.loading != previous.loading || inputs.enabled != previous.enabled {
            self.reschedule = true;
        }
    }

    fn refocused(&mut self, now: Instant) -> bool {
        if !self.inputs.focused {
            return false;
        }
        let mut shared = shared();
        if shared.disabled {
            return false;
        }
        let Some(last) = self.last_fetch else { return false };
        shared.not_modified_streak = 0;
        if now.duration_since(last) >= REFOCUS {
            self.misses = 0;
            self.last_fetch = None;
        }
        true
    }

    fn wait(&self, fresh: bool, now: Instant, interaction: Instant) -> Duration {
        let not_modified = shared().not_modified_streak;
        interval(self.inputs.focused, now.saturating_duration_since(interaction), if fresh { 0 } else { self.misses }, not_modified)
    }

    fn schedule(&mut self, now: Instant, interaction: Instant, cwd: &Path) {
        self.generation += 1;
        self.timer = None;
        if !self.inputs.enabled || shared().disabled {
            return;
        }
        self.seen_interaction = None;
        self.interaction_mark = now;
        let wait = self.wait(true, now, interaction);
        let since = self.last_fetch.map_or(Duration::MAX, |at| now.duration_since(at));
        if since >= wait {
            self.run(now, interaction, cwd);
        } else {
            self.timer = Some(now + (wait - since));
        }
    }

    fn run(&mut self, now: Instant, interaction: Instant, cwd: &Path) {
        if self.seen_interaction != Some(interaction) {
            self.seen_interaction = Some(interaction);
            self.interaction_mark = now;
        } else if now.duration_since(self.interaction_mark) >= IDLE_STOP {
            return;
        }
        let cwd = cwd.to_path_buf();
        let task = tokio::spawn(async move {
            let started = Instant::now();
            let found = lookup(cwd).await;
            (found, started.elapsed())
        });
        self.fetch = Some((self.generation, now, task));
    }

    fn reap(&mut self, interaction: Instant) {
        if !self.fetch.as_ref().is_some_and(|(_, _, handle)| handle.is_finished()) {
            return;
        }
        let Some((generation, started, handle)) = self.fetch.take() else { return };
        let (found, took) = handle.now_or_never().and_then(Result::ok).unwrap_or((Lookup::Absent, Duration::ZERO));
        if generation != self.generation {
            return;
        }
        let now = Instant::now();
        self.last_fetch = Some(started);
        let failed = matches!(found, Lookup::Failed);
        let (pr, not_modified, unauthenticated) = match found {
            Lookup::Found { pr, not_modified } => (Some(pr), not_modified, None),
            Lookup::Unauthenticated(kind) => (None, false, Some(kind)),
            Lookup::Absent | Lookup::Failed => (None, false, None),
        };
        self.misses = if unauthenticated.is_some() {
            1
        } else if pr.is_none() {
            self.misses + 1
        } else {
            0
        };
        {
            let mut shared = shared();
            shared.bad_streak = if failed { shared.bad_streak + 1 } else { 0 };
            shared.not_modified_streak = if not_modified { shared.not_modified_streak + 1 } else { 0 };
        }
        if !(self.updated && self.pr == pr && self.unauthenticated == unauthenticated) {
            self.pr = pr;
            self.unauthenticated = unauthenticated;
            self.updated = true;
        }
        {
            let mut shared = shared();
            if shared.bad_streak >= BAD_STREAK_LIMIT || took > SLOW {
                shared.disabled = true;
                return;
            }
        }
        self.timer = Some(now + self.wait(false, now, interaction));
    }
}

pub(super) struct PrStatus {
    poller: Poller,
    pub(super) current: Option<Pr>,
    needs_auth: Option<Unauthenticated>,
    background: Option<(Option<SystemTime>, Option<(u64, String)>)>,
    setting: Option<(Option<SystemTime>, bool)>,
}

impl PrStatus {
    pub(super) fn new() -> Self {
        Self {
            poller: Poller::new(),
            current: None,
            needs_auth: None,
            background: None,
            setting: None,
        }
    }

    fn setting_enabled(&mut self) -> bool {
        let stamp = std::fs::metadata(crate::config::global_config_path()).and_then(|meta| meta.modified()).ok();
        match self.setting {
            Some((seen, enabled)) if seen == stamp => enabled,
            _ => {
                let enabled = crate::config::read_global_root().get("prStatusFooterEnabled").and_then(Value::as_bool).unwrap_or(true);
                self.setting = Some((stamp, enabled));
                enabled
            }
        }
    }

    fn background_pr(&mut self) -> Option<(u64, String)> {
        let path = crate::config::config_dir().join("jobs").join(crate::bg_rv::job_id()?).join("state.json");
        let stamp = std::fs::metadata(&path).and_then(|meta| meta.modified()).ok();
        if let Some((seen, known)) = &self.background {
            if *seen == stamp {
                return known.clone();
            }
        }
        let read = std::fs::read_to_string(&path).ok().and_then(|text| serde_json::from_str::<Value>(&text).ok()).and_then(|state| linked_pr(&state));
        let known = read.or_else(|| self.background.as_ref().and_then(|(_, known)| known.clone()));
        self.background = Some((stamp, known.clone()));
        known
    }
}

impl App {
    pub(super) fn service_pr_status(&mut self) {
        let focus_unknown = crate::notify::terminal_focus().is_none();
        let background = crate::bg_rv::background_session();
        let footer_on = !(background && focus_unknown) && self.pr_status.setting_enabled();
        let remote = self.remote.is_some();
        let enabled = footer_on && !remote;
        let inputs = Inputs { loading: self.agent.is_some(), enabled, focused: !self.terminal_blurred };
        let cwd = self.rt.cwd();
        let poller = &mut self.pr_status.poller;
        poller.service(inputs, crate::notify::last_interaction(), &cwd);
        let polled = if enabled { poller.pr.clone() } else { None };
        let unauthenticated = poller.unauthenticated;
        let settled = poller.updated || shared().disabled;
        let linked = if background && !remote { self.pr_status.background_pr() } else { None };
        let derived = polled.or_else(|| {
            linked.map(|(number, url)| {
                let forge = if MERGE_REQUEST.is_match(&url) { Forge::GitLab } else { Forge::GitHub };
                Pr { number, url, review: None, forge }
            })
        });
        let needs_auth = if derived.is_none() && enabled { unauthenticated } else { None };
        if needs_auth != self.pr_status.needs_auth {
            super::frame_clock::changed();
            self.pr_status.needs_auth = needs_auth;
        }
        let keep = !settled
            && self.pr_status.current.as_ref().is_some_and(|shown| {
                derived.as_ref().map_or(true, |next| {
                    next.number == shown.number && next.forge == shown.forge && next.review.is_none() && shown.review.is_some()
                })
            });
        if !keep && self.pr_status.current != derived {
            super::frame_clock::changed();
            self.pr_status.current = derived;
        }
    }

    pub(super) fn pr_footer_text(&self) -> Option<String> {
        match (&self.pr_status.current, self.pr_status.needs_auth) {
            (Some(pr), _) => Some(format!("{} {}", pr.prefix(), pr.label())),
            (None, Some(kind)) => Some(kind.hint().to_string()),
            (None, None) => None,
        }
    }

    pub(super) fn style_pr_link(&self, spans: &mut Vec<Span<'static>>) {
        let Some(pr) = &self.pr_status.current else { return };
        let segment = format!("\u{b7} {} {}", pr.prefix(), pr.label());
        let Some((index, at)) = spans.iter().enumerate().find_map(|(index, span)| {
            let content = span.content.as_ref();
            content
                .match_indices(&segment)
                .map(|(at, _)| at)
                .find(|at| content[at + segment.len()..].is_empty() || content[at + segment.len()..].starts_with(' '))
                .map(|at| (index, at))
        }) else {
            return;
        };
        let content = spans[index].content.to_string();
        let style = spans[index].style;
        let colour = match pr.review {
            Some(ReviewState::Approved) => Some(self.theme.success),
            Some(ReviewState::ChangesRequested) => Some(self.theme.error),
            Some(ReviewState::Pending) => Some(self.theme.warning),
            Some(ReviewState::Draft) | None => None,
        };
        let mut label = colour.map_or_else(|| self.theme.dim_style(), |colour: Color| Style::default().fg(colour));
        if link_supported() {
            let url = match pr.forge {
                Forge::GitHub => templated(&pr.url, crate::config::setting_by_source("prUrlTemplate").last().and_then(|(_, value)| value.as_str())),
                Forge::GitLab => pr.url.clone(),
            };
            label = label.add_modifier(Modifier::UNDERLINED);
            if let Some(id) = crate::ansi::register_link(&url) {
                label = label.patch(crate::ansi::link_style(id));
            }
        }
        let end = at + segment.len();
        let mut replacement = vec![
            Span::styled(content[..at + "\u{b7} ".len()].to_string(), style),
            Span::styled(pr.prefix(), self.theme.dim_style()),
            Span::raw(" "),
            Span::styled(pr.label(), label),
        ];
        if end < content.len() {
            replacement.push(Span::styled(content[end..].to_string(), style));
        }
        spans.splice(index..=index, replacement);
    }
}

pub(crate) fn link_supported() -> bool {
    if let Some(hyperlinks) = crate::bg_rv::attacher().and_then(|attacher| attacher.hyperlinks) {
        return hyperlinks;
    }
    crate::daemon_client::force_hyperlink().unwrap_or(true)
}

pub(super) fn templated(url: &str, template: Option<&str>) -> String {
    static PULL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^https://([\w.-]+)/([\w.-]+)/([\w.-]+)/pull/(\d+)\b").expect("valid regex"));
    let Some(template) = template.filter(|template| !template.is_empty()) else { return url.to_string() };
    let Some(parts) = PULL.captures(url) else { return url.to_string() };
    let number = parts[4].parse::<u64>().map_or_else(|_| parts[4].to_string(), |number| number.to_string());
    template
        .replace("{host}", &parts[1])
        .replace("{owner}", &parts[2])
        .replace("{repo}", &parts[3])
        .replace("{number}", &number)
        .replace("{url}", url)
}

static MERGE_REQUEST: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"/-/merge_requests/\d").expect("valid regex"));

fn linked_pr(state: &Value) -> Option<(u64, String)> {
    let child = state.get("children")?.as_array()?.iter().find(|child| {
        child.get("kind").and_then(Value::as_str) != Some("frame")
            && !child.get("href").and_then(Value::as_str).is_some_and(|href| href.chars().any(|ch| ch.is_control()))
    })?;
    let url = child.get("href")?.as_str()?.to_string();
    let number = match child.get("id")? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) if text.trim().is_empty() => 0.0,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        Value::Null => 0.0,
        Value::Bool(flag) => f64::from(u8::from(*flag)),
        _ => return None,
    };
    (number.is_finite() && number >= 0.0 && number.fract() == 0.0).then_some((number as u64, url))
}

async fn lookup(cwd: PathBuf) -> Lookup {
    if !cwd.ancestors().any(|dir| dir.join(".git").exists()) {
        return Lookup::Absent;
    }
    let (branch, default) = tokio::join!(current_branch(&cwd), default_branch(&cwd));
    if branch == default {
        return Lookup::Absent;
    }
    match github(&cwd, &branch).await {
        Lookup::Absent => gitlab(&cwd).await,
        found => found,
    }
}

async fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = crate::sandbox::helper_env::launch(crate::platform::command_async("git")
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true))
        .output()
        .await
        .ok()?;
    output.status.success().then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

async fn current_branch(cwd: &Path) -> String {
    git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).await.filter(|name| !name.is_empty()).unwrap_or_else(|| "HEAD".into())
}

async fn default_branch(cwd: &Path) -> String {
    let exists = |name: String| async move { git(cwd, &["show-ref", "--verify", "--quiet", &format!("refs/remotes/origin/{name}")]).await.is_some() };
    if let Some(name) = git(cwd, &["symbolic-ref", "-q", "refs/remotes/origin/HEAD"])
        .await
        .and_then(|target| target.strip_prefix("refs/remotes/origin/").map(str::to_string))
        .filter(|name| !name.is_empty())
    {
        if exists(name.clone()).await {
            return name;
        }
    }
    for name in ["main", "master"] {
        if exists(name.to_string()).await {
            return name.to_string();
        }
    }
    "main".into()
}

async fn origin_url(cwd: &Path) -> Option<String> {
    match git(cwd, &["config", "--get", "remote.origin.pushurl"]).await.filter(|url| !url.is_empty()) {
        Some(url) => Some(url),
        None => git(cwd, &["config", "--get", "remote.origin.url"]).await.filter(|url| !url.is_empty()),
    }
}

fn remote_slug(url: &str) -> Option<String> {
    static SCP: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^git@([^:/@]+):(.+?)(?:\.git)?$").expect("valid regex"));
    static URL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^(?:https?|ssh)://(?:[^@/?#]*@)?([^/?#@]+)/(.+?)(?:\.git)?$").expect("valid regex"));
    let url = url.trim();
    if url.is_empty() || url.chars().any(char::is_control) {
        return None;
    }
    let parts = SCP.captures(url).or_else(|| URL.captures(url))?;
    let (host, path) = (&parts[1], &parts[2]);
    if unsafe_path(path) {
        return None;
    }
    Some(format!("{host}/{path}").to_lowercase())
}

fn unsafe_path(path: &str) -> bool {
    let escaped = path.as_bytes().windows(3).any(|window| window[0] == b'%' && window[1].is_ascii_hexdigit() && window[2].is_ascii_hexdigit());
    path.contains('\\') || escaped || path.split(['/', '?', '#']).any(|segment| segment == "." || segment == "..")
}

struct Repo {
    host: String,
    owner: String,
    repo: String,
}

fn repo_of(url: &str) -> Option<Repo> {
    static IPV4: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[\d.]+$").expect("valid regex"));
    static IPV6: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)^\[?[0-9a-f:]+\]?$").expect("valid regex"));
    let slug = remote_slug(url)?;
    let parts: Vec<&str> = slug.split('/').collect();
    if parts.len() < 3 || IPV4.is_match(parts[0]) || IPV6.is_match(parts[0]) {
        return None;
    }
    Some(Repo { host: parts[0].into(), owner: parts[1].into(), repo: parts[2].into() })
}

fn host_key(host: &str) -> String {
    let host: String = host.chars().filter(|ch| !matches!(ch, '\t' | '\n' | '\r')).collect::<String>().to_lowercase();
    host.trim_end_matches('.').to_string()
}

fn is_github(host: &str) -> bool {
    let mut key = host_key(host);
    while let Some(rest) = key.strip_prefix("www.") {
        key = rest.to_string();
    }
    key == "github.com"
}

fn gh_host_is(host: &str) -> bool {
    crate::runtime_env::var("GH_HOST").ok().filter(|configured| !configured.is_empty()).is_some_and(|configured| {
        let key = host_key(&configured);
        !key.is_empty() && key == host_key(host)
    })
}

fn env_nonempty(name: &str) -> Option<String> {
    crate::runtime_env::var(name).ok().filter(|value| !value.is_empty())
}

fn on_path(program: &str) -> bool {
    crate::runtime_env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| std::fs::metadata(dir.join(program)).is_ok_and(|meta| meta.is_file()))
    })
}

async fn token(host: &str) -> Token {
    if let Some(token) = shared().tokens.get(host).cloned() {
        return token;
    }
    let token = resolve_token(host).await;
    shared().tokens.insert(host.to_string(), token.clone());
    token
}

async fn resolve_token(host: &str) -> Token {
    let from_env = if is_github(host) {
        env_nonempty("GH_TOKEN").or_else(|| env_nonempty("GITHUB_TOKEN"))
    } else if gh_host_is(host) {
        env_nonempty("GH_ENTERPRISE_TOKEN").or_else(|| env_nonempty("GITHUB_ENTERPRISE_TOKEN"))
    } else {
        None
    };
    if let Some(token) = from_env {
        return Token::Token(token);
    }
    if !on_path("gh") {
        return Token::GhMissing;
    }
    if cfg!(target_os = "linux") && cloud_container() && !gh_configured() {
        return Token::NoToken;
    }
    let mut command = crate::platform::command_async("gh");
    command
        .args(["auth", "token", "--hostname", host])
        .env("GH_TOKEN", "")
        .env("GITHUB_TOKEN", "")
        .env("GH_ENTERPRISE_TOKEN", "")
        .env("GITHUB_ENTERPRISE_TOKEN", "")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    match tokio::time::timeout(Duration::from_millis(5000), command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if token.is_empty() { Token::NoToken } else { Token::Token(token) }
        }
        _ => Token::NoToken,
    }
}

fn cloud_container() -> bool {
    matches!(crate::runtime_env::var("CLAUDE_CODE_REMOTE").as_deref(), Ok("1" | "true")) && crate::runtime_env::var_os("CLAUDE_CODE_ENVIRONMENT_KIND").is_none()
}

fn gh_configured() -> bool {
    let config_home = env_nonempty("XDG_CONFIG_HOME").map(PathBuf::from).or_else(|| env_nonempty("HOME").map(|home| Path::new(&home).join(".config")));
    let Some(dir) = env_nonempty("GH_CONFIG_DIR").map(PathBuf::from).or_else(|| config_home.map(|home| home.join("gh"))) else { return true };
    if !dir.is_absolute() {
        return true;
    }
    match std::fs::read_dir(&dir) {
        Ok(entries) => entries.flatten().any(|entry| matches!(entry.file_name().to_str(), Some("hosts.yml" | "config.yml"))),
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn client() -> &'static reqwest::Client {
    static CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
        crate::onboarding::provider::extra_roots(crate::runtime_env::http_builder())
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    });
    &CLIENT
}

fn user_agent() -> String {
    format!("claude-code/{}", crate::config::VERSION)
}

fn api_root(host: &str) -> String {
    if is_github(host) { "https://api.github.com".into() } else { format!("https://{host}/api/v3") }
}

fn graphql_endpoint(host: &str) -> String {
    if is_github(host) { "https://api.github.com/graphql".into() } else { format!("https://{host}/api/graphql") }
}

fn encode_component(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn rest(url: &str, token: &str) -> reqwest::RequestBuilder {
    client()
        .get(url)
        .header("authorization", format!("Bearer {token}"))
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", GITHUB_API_VERSION)
        .header("user-agent", user_agent())
}

struct Listed {
    status: u16,
    headers: reqwest::header::HeaderMap,
    body: Option<Value>,
    redirected: Option<String>,
}

async fn github(cwd: &Path, branch: &str) -> Lookup {
    let started_ms = now_ms();
    if crate::config::essential_traffic_only() || backing_off() {
        return Lookup::Absent;
    }
    if branch == "main" || branch == "master" {
        return Lookup::Absent;
    }
    let Some(origin) = origin_url(cwd).await.and_then(|url| repo_of(&url)) else { return Lookup::Absent };
    let token = match token(&origin.host).await {
        Token::Token(token) => token,
        other => {
            if !is_github(&origin.host) && !gh_host_is(&origin.host) {
                return Lookup::Absent;
            }
            shared().tokens.remove(&origin.host);
            return Lookup::Unauthenticated(match other {
                Token::GhMissing => Unauthenticated::GhMissing,
                _ => Unauthenticated::NeedsAuth,
            });
        }
    };
    let (base_owner, base_repo) = base_repo(cwd, &origin, &token).await;
    let (etag, previous, redirected) = {
        let mut shared = shared();
        let direct = shared.direct_for(branch);
        (direct.etag.clone(), direct.pr.clone().map(|pr| (pr, direct.review_decision.clone())), direct.redirected_list_url.clone())
    };
    let root = api_root(&origin.host);
    let list_url = format!(
        "{root}/repos/{base_owner}/{base_repo}/pulls?head={}:{}&state=open&per_page=1",
        encode_component(&origin.owner),
        encode_component(branch)
    );
    let listed = tokio::time::timeout(REQUEST_TIMEOUT, list(&list_url, redirected, &root, &token, etag)).await;
    let Ok(Ok(listed)) = listed else { return Lookup::Failed };
    let mut fresh = false;
    {
        let mut shared = shared();
        let failed = !(listed.status == 304 || (200..300).contains(&listed.status));
        if failed {
            if listed.status == 401 {
                shared.tokens.remove(&origin.host);
            } else if listed.status == 403 || listed.status == 429 {
                shared.back_off_from(&listed.headers);
            }
        }
        let direct = shared.direct_for(branch);
        if let Some(url) = listed.redirected {
            direct.redirected_list_url = Some(url);
        }
        if failed {
            return Lookup::Failed;
        }
        if listed.status != 304 {
            direct.etag = listed.headers.get("etag").and_then(|value| value.to_str().ok()).map(str::to_string);
            fresh = true;
            let first = listed.body.as_ref().and_then(first_open_pr);
            if first.as_ref().is_some_and(|first| direct.pr.as_ref().map(|pr| pr.number) != Some(first.number)) {
                direct.review_decision.clear();
            }
            direct.pr = first;
        }
    }
    let (open, mut decision, last_review) = {
        let mut shared = shared();
        let direct = shared.direct_for(branch);
        let Some(open) = direct.pr.clone() else { return Lookup::Absent };
        (open, direct.review_decision.clone(), direct.last_review_fetch_ms)
    };
    let mut unavailable = false;
    if fresh || now_ms().saturating_sub(last_review) >= REVIEW_EVERY_MS {
        match review_decision(&origin.host, &base_owner, &base_repo, &token, open.number).await {
            Some(fetched) => {
                decision = fetched;
                let mut shared = shared();
                let direct = shared.direct_for(branch);
                if direct.pr.as_ref().map(|pr| pr.number) == Some(open.number) {
                    direct.review_decision = decision.clone();
                    direct.last_review_fetch_ms = started_ms;
                }
            }
            None => unavailable = true,
        }
    }
    let not_modified = !unavailable && previous.as_ref() == Some(&(open.clone(), decision.clone()));
    Lookup::Found {
        pr: Pr { number: open.number, url: open.url, review: Some(ReviewState::github(open.draft, &decision)), forge: Forge::GitHub },
        not_modified,
    }
}

async fn list(url: &str, redirected: Option<String>, root: &str, token: &str, etag: Option<String>) -> reqwest::Result<Listed> {
    let send = |target: String| {
        let mut request = rest(&target, token);
        if let Some(etag) = &etag {
            request = request.header("if-none-match", etag.as_str());
        }
        request.send()
    };
    let mut response = send(redirected.unwrap_or_else(|| url.to_string())).await?;
    let mut moved = None;
    if matches!(response.status().as_u16(), 301 | 302 | 307 | 308) {
        let location = response.headers().get("location").and_then(|value| value.to_str().ok()).map(str::to_string);
        let target = location.and_then(|location| reqwest::Url::parse(url).ok()?.join(&location).ok());
        let origin = reqwest::Url::parse(root).ok().map(|root| root.origin());
        if let Some(target) = target.filter(|target| Some(target.origin()) == origin) {
            moved = Some(target.to_string());
            response = send(target.to_string()).await?;
        }
    }
    let status = response.status().as_u16();
    let headers = response.headers().clone();
    // `Se.json()` throwing is a failed lookup, as any other fetch error.
    let body = if response.status().is_success() { Some(response.json::<Value>().await?) } else { None };
    Ok(Listed { status, headers, body, redirected: moved })
}

fn first_open_pr(body: &Value) -> Option<OpenPr> {
    let entries = body.as_array()?;
    let parsed: Option<Vec<OpenPr>> = entries
        .iter()
        .map(|entry| {
            Some(OpenPr {
                number: entry.get("number")?.as_u64()?,
                url: entry.get("html_url")?.as_str()?.to_string(),
                draft: entry.get("draft")?.as_bool()?,
            })
        })
        .collect();
    parsed?.into_iter().next()
}

async fn review_decision(host: &str, owner: &str, repo: &str, token: &str, number: u64) -> Option<String> {
    let body = format!(r#"{{"query":{},"variables":{{"o":{},"r":{},"n":{number}}}}}"#, json!(REVIEW_QUERY), json!(owner), json!(repo));
    let request = client()
        .post(graphql_endpoint(host))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .header("user-agent", user_agent())
        .body(body)
        .send();
    let reply = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = request.await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Value>().await.ok()
    })
    .await
    .ok()??;
    let data = reply.get("data").filter(|data| data.is_object())?;
    let repository = data.get("repository")?;
    if repository.is_null() {
        return Some(String::new());
    }
    let pull = repository.as_object()?.get("pullRequest")?;
    if pull.is_null() {
        return Some(String::new());
    }
    match pull.as_object()?.get("reviewDecision")? {
        Value::Null => Some(String::new()),
        Value::String(decision) => Some(decision.clone()),
        _ => None,
    }
}

async fn base_repo(cwd: &Path, origin: &Repo, token: &str) -> (String, String) {
    let key = format!("{}/{}/{}", origin.host, origin.owner, origin.repo);
    if let Some(known) = shared().base_repo.as_ref().filter(|known| known.for_origin == key) {
        return (known.owner.clone(), known.repo.clone());
    }
    let upstream = tokio::time::timeout(Duration::from_millis(2000), git(cwd, &["config", "--get", "remote.upstream.url"]))
        .await
        .ok()
        .flatten()
        .filter(|url| !url.is_empty())
        .and_then(|url| repo_of(&url))
        .filter(|upstream| upstream.host == origin.host);
    let (owner, repo) = match upstream {
        Some(upstream) => (upstream.owner, upstream.repo),
        None => fork_parent(origin, token).await.unwrap_or_else(|| (origin.owner.clone(), origin.repo.clone())),
    };
    shared().base_repo = Some(BaseRepo { for_origin: key, owner: owner.clone(), repo: repo.clone() });
    (owner, repo)
}

async fn fork_parent(origin: &Repo, token: &str) -> Option<(String, String)> {
    let url = format!("{}/repos/{}/{}", api_root(&origin.host), origin.owner, origin.repo);
    let body = tokio::time::timeout(REQUEST_TIMEOUT, async {
        let response = rest(&url, token).send().await.ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json::<Value>().await.ok()
    })
    .await
    .ok()??;
    let parent = body.get("parent").filter(|parent| !parent.is_null())?;
    Some((parent.pointer("/owner/login")?.as_str()?.to_string(), parent.get("name")?.as_str()?.to_string()))
}

fn github_remote(host: &str) -> bool {
    static PORT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r":\d+$").expect("valid regex"));
    let host = PORT.replace(host, "");
    if is_github(&host) {
        return true;
    }
    let mut key = host_key(&host);
    while let Some(rest) = key.strip_prefix("www.") {
        key = rest.to_string();
    }
    key == "ssh.github.com"
}

async fn gitlab(cwd: &Path) -> Lookup {
    static UNAUTHENTICATED: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?m)^\s*\S+ has not been authenticated with glab\s*$").expect("valid regex"));
    if crate::config::essential_traffic_only() {
        return Lookup::Absent;
    }
    if !*shared().glab_on_path.get_or_insert_with(|| on_path("glab")) {
        return Lookup::Absent;
    }
    let pushurl = git(cwd, &["config", "--get", "remote.origin.pushurl"]).await.and_then(|url| remote_slug(&url));
    let slug = match pushurl {
        Some(slug) => Some(slug),
        None => git(cwd, &["config", "--get", "remote.origin.url"]).await.and_then(|url| remote_slug(&url)),
    };
    let Some(host) = slug.and_then(|slug| slug.split('/').next().map(str::to_string)).filter(|host| !host.is_empty())
    else {
        return Lookup::Absent;
    };
    if github_remote(&host) || shared().unauthenticated_hosts.contains(&host) {
        return Lookup::Absent;
    }
    let folder = if crate::config::growthbook_safe_gate("tengu_slate_sextant", true) {
        match glab_folder(cwd).await {
            Some(folder) => folder,
            None => return Lookup::Absent,
        }
    } else {
        cwd.to_path_buf()
    };
    let mut command = crate::platform::command_async("glab");
    command
        .args(["mr", "view", "-F", "json"])
        .current_dir(&folder)
        .env_remove("GITLAB_TOKEN")
        .env_remove("GITLAB_ACCESS_TOKEN")
        .env_remove("OAUTH_TOKEN")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    let (success, stdout, stderr) = match tokio::time::timeout(GLAB_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => (output.status.success(), String::from_utf8_lossy(&output.stdout).into_owned(), String::from_utf8_lossy(&output.stderr).into_owned()),
        _ => (false, String::new(), String::new()),
    };
    let reply = serde_json::from_str::<Value>(&stdout).ok();
    let reported_error = |reply: &Value| reply.get("error").is_some_and(Value::is_object);
    if !success {
        if UNAUTHENTICATED.is_match(&stdout) || UNAUTHENTICATED.is_match(&stderr) {
            shared().unauthenticated_hosts.insert(host);
            return Lookup::Absent;
        }
        return match reply {
            Some(reply) if reported_error(&reply) => Lookup::Absent,
            _ => Lookup::Failed,
        };
    }
    let Some(reply) = reply else { return Lookup::Failed };
    if reported_error(&reply) {
        return Lookup::Absent;
    }
    let Some(request) = merge_request(&reply) else { return Lookup::Failed };
    let (iid, state, draft, merge_status, url) = request;
    if !merge_request_url(&url, iid) {
        return Lookup::Absent;
    }
    if state != "opened" {
        return Lookup::Absent;
    }
    let review = if draft {
        ReviewState::Draft
    } else if merge_status.as_deref() == Some("mergeable") {
        ReviewState::Approved
    } else {
        ReviewState::Pending
    };
    Lookup::Found { pr: Pr { number: iid, url, review: Some(review), forge: Forge::GitLab }, not_modified: false }
}

async fn glab_folder(cwd: &Path) -> Option<PathBuf> {
    let project_root = std::env::current_dir().ok();
    let sandboxed = crate::sandbox::Policy::session().active();
    let (sandbox_seen, checkout) = {
        let mut state = shared();
        state.sandbox_seen |= sandboxed;
        let checkout = project_root.map(|root| {
            state.checkout_by_project_root.entry(root.clone()).or_insert_with(|| paths_git_root(&root)).clone()
        });
        (state.sandbox_seen, checkout.flatten())
    };
    let folder = match settle_folder(cwd, sandbox_seen, checkout.as_deref()) {
        Folder::Run(folder) => folder,
        Folder::Refused => return None,
    };
    if shared().folders_with_glab_config.contains(&folder) {
        return None;
    }
    let parent = Path::new(&folder).parent().map(|parent| parent.to_path_buf());
    let nested = parent.is_some_and(|parent| paths_git_root(&parent).is_some());
    let config = if sandbox_seen || nested { glab_config(Path::new(&folder)).await } else { GlabConfig::None };
    match config {
        GlabConfig::None => Some(PathBuf::from(folder)),
        GlabConfig::Found => {
            shared().folders_with_glab_config.insert(folder);
            None
        }
        GlabConfig::Unreadable => None,
    }
}

fn paths_git_root(path: &Path) -> Option<String> {
    crate::bash_guards::worktree::paths::git_root(&path.to_string_lossy())
}

#[derive(Debug, PartialEq, Eq)]
enum Folder {
    Run(String),
    Refused,
}

fn settle_folder(cwd: &Path, sandbox_seen: bool, session_checkout: Option<&str>) -> Folder {
    let Some(folder) = paths_git_root(cwd) else { return Folder::Refused };
    if !sandbox_seen {
        return Folder::Run(folder);
    }
    let Some(checkout) = session_checkout else { return Folder::Refused };
    match (crate::platform::canonicalize(checkout), crate::platform::canonicalize(&folder)) {
        (Ok(left), Ok(right)) if left == right => Folder::Run(checkout.to_string()),
        _ => Folder::Refused,
    }
}

#[derive(Debug, PartialEq, Eq)]
enum GlabConfig {
    None,
    Found,
    Unreadable,
}

async fn glab_config(folder: &Path) -> GlabConfig {
    let folder_text = folder.to_string_lossy();
    if paths_git_root(folder).as_deref() != Some(folder_text.as_ref()) || !folder.join(".git").exists() {
        return GlabConfig::Unreadable;
    }
    let output = crate::sandbox::helper_env::launch(crate::platform::command_async("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(folder)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true))
        .output()
        .await;
    let Ok(output) = output else { return GlabConfig::Unreadable };
    let text = String::from_utf8_lossy(&output.stdout);
    let git_dir = text.strip_suffix('\n').map(|rest| rest.strip_suffix('\r').unwrap_or(rest)).unwrap_or(&text);
    if !output.status.success()
        || git_dir.is_empty()
        || git_dir != git_dir.trim()
        || git_dir.contains(['\r', '\n', '\u{fffd}'])
    {
        return GlabConfig::Unreadable;
    }
    for dir in [folder.join(".git"), PathBuf::from(git_dir)] {
        let config = dir.join("glab-cli");
        let found = std::fs::symlink_metadata(&config).and_then(|meta| {
            if meta.file_type().is_symlink() {
                Ok(())
            } else {
                std::fs::symlink_metadata(config.join("config.yml")).map(drop)
            }
        });
        match found {
            Ok(()) => return GlabConfig::Found,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound || crate::platform::errno(&error) == Some(20) => {}
            Err(_) => return GlabConfig::Unreadable,
        }
    }
    GlabConfig::None
}

fn merge_request(reply: &Value) -> Option<(u64, String, bool, Option<String>, String)> {
    let object = reply.as_object()?;
    let iid = object.get("iid")?.as_u64().filter(|iid| (1..=9_007_199_254_740_991).contains(iid))?;
    let state = object.get("state")?.as_str()?.to_string();
    let draft = match object.get("draft") {
        None => false,
        Some(value) => value.as_bool()?,
    };
    let merge_status = match object.get("detailed_merge_status") {
        None => None,
        Some(value) => Some(value.as_str()?.to_string()),
    };
    let url = object.get("web_url")?.as_str()?.to_string();
    Some((iid, state, draft, merge_status, url))
}

fn merge_request_url(url: &str, iid: u64) -> bool {
    static HOST: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?(?:\.[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?)*(?::\d{1,5})?$").expect("valid regex")
    });
    static SEGMENT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"^[A-Za-z0-9_.][\w.-]*$").expect("valid regex"));
    if url.len() > MAX_MR_URL {
        return false;
    }
    let Some(rest) = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")) else { return false };
    let mut parts: Vec<&str> = rest.split('/').collect();
    if parts.len() < 6 || !HOST.is_match(parts[0]) {
        return false;
    }
    let number = parts.pop().unwrap_or_default();
    let tail = [parts.pop(), parts.pop()];
    if tail != [Some("merge_requests"), Some("-")] || number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let path_ok = parts[1..].iter().all(|segment| *segment != "." && *segment != ".." && SEGMENT.is_match(segment));
    path_ok && parts.len() >= 3 && number.parse::<u64>().ok() == Some(iid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cadence_takes_the_slowest_rule() {
        let quick = Duration::from_secs(1);
        assert_eq!(interval(true, quick, 0, 0), Duration::from_millis(90_000));
        assert_eq!(interval(false, quick, 0, 0), Duration::from_millis(300_000));
        assert_eq!(interval(true, Duration::from_secs(400), 0, 0), Duration::from_millis(600_000));
        assert_eq!(interval(true, quick, 2, 1), Duration::from_millis(900_000));
        assert_eq!(interval(true, quick, 0, 3), Duration::from_millis(300_000));
    }

    #[test]
    fn pushes_and_pr_actions_bump() {
        assert!(bumps_pr_status("git push origin feature"));
        assert!(bumps_pr_status("git -C repo push"));
        assert!(bumps_pr_status("gh pr create --fill"));
        assert!(bumps_pr_status("glab mr note 3 -m hi"));
        assert!(bumps_pr_status("gh pr review 12 --approve"));
        assert!(!bumps_pr_status("# gh pr review 12"));
        assert!(bumps_pr_status("gh api repos/a/b/pulls -f title=x"));
        assert!(!bumps_pr_status("gh api repos/a/b/pulls"));
        assert!(bumps_pr_status("curl -X POST https://api.github.com/repos/a/b/pulls"));
        assert!(!bumps_pr_status("curl -X POST https://api.github.com/repos/a/b/pulls/3"));
        assert!(!bumps_pr_status("gh pr view"));
        assert!(bumps_pr_status("echo 'git push'"));
    }

    #[test]
    fn remotes_name_their_repository() {
        let repo = repo_of("git@github.com:Acme/Tool.git").expect("scp remote");
        assert_eq!((repo.host.as_str(), repo.owner.as_str(), repo.repo.as_str()), ("github.com", "acme", "tool"));
        let repo = repo_of("https://user@ghe.example.com/team/app").expect("url remote");
        assert_eq!((repo.host.as_str(), repo.owner.as_str(), repo.repo.as_str()), ("ghe.example.com", "team", "app"));
        assert!(repo_of("https://10.0.0.1/a/b").is_none());
        assert!(repo_of("https://github.com/a/../b").is_none());
    }

    #[test]
    fn templates_fill_pull_request_parts() {
        let url = "https://github.com/acme/tool/pull/12";
        assert_eq!(templated(url, Some("https://review.example/{owner}/{repo}/{number}")), "https://review.example/acme/tool/12");
        assert_eq!(templated(url, None), url);
        assert_eq!(templated("https://gitlab.com/a/b/-/merge_requests/3", Some("{number}")), "https://gitlab.com/a/b/-/merge_requests/3");
    }

    #[test]
    fn merge_request_urls_must_name_the_request() {
        assert!(merge_request_url("https://gitlab.com/group/project/-/merge_requests/7", 7));
        assert!(merge_request_url("http://git.example:8443/a/b/c/-/merge_requests/7", 7));
        assert!(!merge_request_url("https://gitlab.com/group/project/-/merge_requests/8", 7));
        assert!(!merge_request_url("https://gitlab.com/project/-/merge_requests/7", 7));
        assert!(!merge_request_url("https://gitlab.com/../project/-/merge_requests/7", 7));
    }

    #[test]
    fn review_states_follow_the_decision() {
        assert_eq!(ReviewState::github(true, "APPROVED"), ReviewState::Draft);
        assert_eq!(ReviewState::github(false, "APPROVED"), ReviewState::Approved);
        assert_eq!(ReviewState::github(false, "CHANGES_REQUESTED"), ReviewState::ChangesRequested);
        assert_eq!(ReviewState::github(false, ""), ReviewState::Pending);
        let pr = Pr { number: 3, url: "u".into(), review: Some(ReviewState::Pending), forge: Forge::GitLab };
        assert_eq!(pr.payload(), json!({"number": 3, "url": "u", "review_state": "pending", "kind": "mr"}));
        let pr = Pr { number: 4, url: "v".into(), review: None, forge: Forge::GitHub };
        assert_eq!(pr.payload(), json!({"number": 4, "url": "v"}));
    }

    #[test]
    fn job_records_link_their_first_pull_request() {
        let state = json!({"children": [
            {"id": "page", "href": "https://claude.ai/code/frame/x", "kind": "frame"},
            {"id": "12", "href": "https://github.com/acme/tool/pull/12", "kind": "pr"},
        ]});
        assert_eq!(linked_pr(&state), Some((12, "https://github.com/acme/tool/pull/12".into())));
        assert_eq!(linked_pr(&json!({"children": [{"id": "https://x/pull/1", "href": "https://x/pull/1", "kind": "pr"}]})), None);
        assert!(MERGE_REQUEST.is_match("https://gitlab.com/a/b/-/merge_requests/3"));
    }

    #[test]
    fn closed_issues_parse_and_filter_acknowledged() {
        let raw = r#"[{"number":10,"title":"Fix crash","closedAt":"2026-12-01T00:00:00Z","stateReason":"COMPLETED"},{"number":11,"title":"Wontfix","closedAt":"2026-12-02T00:00:00Z","stateReason":"NOT_PLANNED"}]"#;
        let parsed = parse_closed_issues(raw).unwrap();
        assert_eq!(parsed.len(), 2);
        let unack = unacknowledged_closed_issues(&parsed, &[10]);
        assert_eq!(unack.len(), 1);
        assert_eq!(unack[0].number, 11);
        assert_eq!(unack[0].state_reason.as_deref(), Some("NOT_PLANNED"));
    }

    #[test]
    fn closed_issue_notice_names_every_issue_so_far() {
        let issue = |number| ClosedIssue { number, title: "t".into(), closed_at: "2026-12-01T00:00:00Z".into(), state_reason: None };
        assert_eq!(closed_issue_text(&[issue(7)]), "\u{2713} Your issue #7 has been closed. Thanks for reporting!");
        assert_eq!(
            closed_issue_text(&[issue(7), issue(9)]),
            "\u{2713} 2 of your issues have been closed (#7, #9). Thanks for reporting!"
        );
        assert_eq!(serde_json::to_string(&[issue(7)]).unwrap(), r#"[{"number":7,"title":"t","closedAt":"2026-12-01T00:00:00Z"}]"#);
        assert_eq!(closed_since(1_767_225_600_000), "2025-12-02");
    }

    #[test]
    fn glab_runs_only_in_the_sessions_checkout_and_never_beside_its_own_config() {
        let base = std::env::temp_dir().join(format!("pr-status-glab-{}", std::process::id()));
        let inner = base.join("outer").join("inner");
        std::fs::create_dir_all(inner.join("src")).unwrap();
        for repo in [base.join("outer"), inner.clone()] {
            let status = std::process::Command::new("git").args(["init", "-q"]).current_dir(&repo).status().unwrap();
            assert!(status.success());
        }
        let inner_text = inner.to_string_lossy().to_string();
        let outer_text = base.join("outer").to_string_lossy().to_string();
        assert_eq!(settle_folder(&inner.join("src"), false, None), Folder::Run(inner_text.clone()));
        assert_eq!(settle_folder(&inner.join("src"), true, Some(&outer_text)), Folder::Refused, "a sandbox keeps glab in the session's checkout");
        assert_eq!(settle_folder(&inner.join("src"), true, None), Folder::Refused);
        assert_eq!(settle_folder(&inner.join("src"), true, Some(&inner_text)), Folder::Run(inner_text.clone()));
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        assert_eq!(runtime.block_on(glab_config(&inner)), GlabConfig::None);
        std::fs::create_dir_all(inner.join(".git/glab-cli")).unwrap();
        assert_eq!(runtime.block_on(glab_config(&inner)), GlabConfig::None, "a glab-cli folder without config.yml is no config");
        std::fs::write(inner.join(".git/glab-cli/config.yml"), "host: x\n").unwrap();
        assert_eq!(runtime.block_on(glab_config(&inner)), GlabConfig::Found);
        assert_eq!(runtime.block_on(glab_config(&inner.join("src"))), GlabConfig::Unreadable, "only a checkout's own root is read");
        std::fs::remove_dir_all(&base).unwrap();
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClosedIssue {
    pub number: u64,
    pub title: String,
    #[serde(rename = "closedAt")]
    pub closed_at: String,
    #[serde(rename = "stateReason", default, skip_serializing_if = "Option::is_none")]
    pub state_reason: Option<String>,
}

const CLOSED_ISSUES_EVERY_MS: i64 = 86_400_000;
const CLOSED_ISSUES_DAYS: i64 = 30;
const CLOSED_ISSUES_GH_TIMEOUT: Duration = Duration::from_millis(5000);
const CLOSED_ISSUES_SHOW_WITHIN: Duration = Duration::from_millis(4000);
pub(super) const CLOSED_ISSUE_NOTICE_TIMEOUT: Duration = Duration::from_millis(10_000);

pub fn closed_issues_cache_path() -> PathBuf {
    crate::config::config_dir().join("cache").join("my-closed-issues.json")
}

pub fn parse_closed_issues(stdout: &str) -> Result<Vec<ClosedIssue>, String> {
    serde_json::from_str::<Vec<ClosedIssue>>(stdout).map_err(|e| format!("Failed to parse gh issue list output: {e}"))
}

pub fn unacknowledged_closed_issues(issues: &[ClosedIssue], acknowledged: &[u64]) -> Vec<ClosedIssue> {
    issues.iter().filter(|i| !acknowledged.contains(&i.number)).cloned().collect()
}

pub fn write_closed_issues_cache(issues: &[ClosedIssue]) -> Result<(), String> {
    let path = closed_issues_cache_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Failed to write closed-issues cache: {e}"))?;
    }
    let body = serde_json::to_string(issues).map_err(|e| format!("Failed to write closed-issues cache: {e}"))?;
    std::fs::write(&path, body).map_err(|e| format!("Failed to write closed-issues cache: {e}"))
}

fn read_closed_issues_cache() -> Vec<ClosedIssue> {
    let path = closed_issues_cache_path();
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                crate::skills::debug_log_line(&format!("closed-issues cache read failed: {error}"));
            }
            return Vec::new();
        }
    };
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            crate::skills::debug_log_line(&format!("closed-issues cache is not valid JSON: {error}"));
            return Vec::new();
        }
    };
    serde_json::from_value(value).unwrap_or_else(|error| {
        crate::skills::debug_log_line(&format!("closed-issues cache failed schema validation: {error}"));
        Vec::new()
    })
}

fn acknowledged_closed_issues(root: &Value) -> Vec<u64> {
    root.get("closedIssuesAcknowledged").and_then(Value::as_array).map_or_else(Vec::new, |numbers| numbers.iter().filter_map(Value::as_u64).collect())
}

fn closed_since(now_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(now_ms - CLOSED_ISSUES_DAYS * 86_400_000)
        .map(|at| at.format("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

async fn check_closed_issues() -> Option<Duration> {
    if crate::config::essential_traffic_only() {
        return None;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_millis() as i64);
    let root = crate::config::read_global_root();
    let last = root.get("closedIssuesLastChecked").and_then(Value::as_i64).unwrap_or(0);
    if now - last < CLOSED_ISSUES_EVERY_MS {
        return None;
    }
    let started = Instant::now();
    let mut command = crate::platform::command_async("gh");
    command
        .args(["issue", "list", "-R", "anthropics/claude-code", "--author", "@me", "--state", "closed", "--search"])
        .arg(format!("closed:>{}", closed_since(now)))
        .args(["--json", "number,title,closedAt,stateReason", "--limit", "30"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    let output = tokio::time::timeout(CLOSED_ISSUES_GH_TIMEOUT, command.output()).await;
    let took = started.elapsed();
    let fetched = match output {
        Ok(Ok(output)) if output.status.success() => match parse_closed_issues(&String::from_utf8_lossy(&output.stdout)) {
            Ok(issues) => Some(
                issues
                    .into_iter()
                    .filter(|issue| issue.state_reason.as_deref() == Some("COMPLETED"))
                    .map(|issue| ClosedIssue { state_reason: None, ..issue })
                    .collect::<Vec<_>>(),
            ),
            Err(error) => {
                crate::skills::debug_log_line(&error);
                None
            }
        },
        _ => None,
    };
    if let Some(issues) = &fetched {
        if let Err(error) = write_closed_issues_cache(issues) {
            crate::skills::debug_log_line(&error);
        }
    }
    let acknowledged = acknowledged_closed_issues(&root);
    let kept: Vec<u64> = match &fetched {
        Some(issues) => acknowledged.iter().copied().filter(|number| issues.iter().any(|issue| issue.number == *number)).collect(),
        None => acknowledged.clone(),
    };
    let _ = crate::config::transact_global(|root| {
        if let Some(object) = root.as_object_mut() {
            object.insert("closedIssuesLastChecked".into(), json!(now));
            if kept != acknowledged {
                object.insert("closedIssuesAcknowledged".into(), json!(kept));
            }
        }
        Ok(())
    });
    Some(took)
}

fn acknowledge_closed_issues(numbers: &[u64]) {
    if numbers.is_empty() {
        return;
    }
    let _ = crate::config::transact_global(|root| {
        let mut acknowledged = acknowledged_closed_issues(root);
        let before = acknowledged.len();
        for number in numbers {
            if !acknowledged.contains(number) {
                acknowledged.push(*number);
            }
        }
        if acknowledged.len() != before {
            if let Some(object) = root.as_object_mut() {
                object.insert("closedIssuesAcknowledged".into(), json!(acknowledged));
            }
        }
        Ok(())
    });
}

pub(super) fn closed_issue_text(issues: &[ClosedIssue]) -> String {
    match issues {
        [issue] => format!("\u{2713} Your issue #{} has been closed. Thanks for reporting!", issue.number),
        _ => {
            let numbers: Vec<String> = issues.iter().map(|issue| format!("#{}", issue.number)).collect();
            format!("\u{2713} {} of your issues have been closed ({}). Thanks for reporting!", issues.len(), numbers.join(", "))
        }
    }
}

#[derive(Default)]
struct ClosedIssueNotice {
    shown: HashSet<u64>,
    named: Vec<ClosedIssue>,
    pending: Option<String>,
}

static CLOSED_ISSUE_NOTICE: LazyLock<Mutex<ClosedIssueNotice>> = LazyLock::new(Mutex::default);
static CLOSED_ISSUE_CHECK: std::sync::Once = std::sync::Once::new();

async fn offer_closed_issues(issues: Vec<ClosedIssue>) {
    let (fresh, text) = {
        let mut state = CLOSED_ISSUE_NOTICE.lock().unwrap_or_else(|error| error.into_inner());
        let fresh: Vec<ClosedIssue> = issues.into_iter().filter(|issue| !state.shown.contains(&issue.number)).collect();
        if fresh.is_empty() {
            return;
        }
        for issue in &fresh {
            state.shown.insert(issue.number);
        }
        state.named.extend(fresh.iter().cloned());
        (fresh, closed_issue_text(&state.named))
    };
    acknowledge_closed_issues(&fresh.iter().map(|issue| issue.number).collect::<Vec<_>>());
    let shown = crate::mods::offer("hint", "closed-issue-notice", "toast").await;
    let mut state = CLOSED_ISSUE_NOTICE.lock().unwrap_or_else(|error| error.into_inner());
    if shown {
        state.pending = Some(text);
    } else {
        state.named.clear();
    }
}

pub(super) fn start_closed_issue_check() {
    CLOSED_ISSUE_CHECK.call_once(|| {
        if crate::tips::provider() != "firstParty" {
            return;
        }
        tokio::spawn(async {
            let acknowledged = acknowledged_closed_issues(&crate::config::read_global_root());
            offer_closed_issues(unacknowledged_closed_issues(&read_closed_issues_cache(), &acknowledged)).await;
            let Some(took) = check_closed_issues().await else { return };
            if took > CLOSED_ISSUES_SHOW_WITHIN {
                return;
            }
            let acknowledged = acknowledged_closed_issues(&crate::config::read_global_root());
            offer_closed_issues(unacknowledged_closed_issues(&read_closed_issues_cache(), &acknowledged)).await;
        });
    });
}

pub(super) fn take_closed_issue_notice() -> Option<String> {
    CLOSED_ISSUE_NOTICE.lock().unwrap_or_else(|error| error.into_inner()).pending.take()
}
