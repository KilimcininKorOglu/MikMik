use crate::util::string_enum;
use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{mpsc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::agentview::ViewRow;

const VIEW_TIMEOUT: Duration = Duration::from_millis(5000);
const BATCH_TIMEOUT: Duration = Duration::from_millis(15_000);
const BATCH_SIZE: usize = 20;
const BATCH_CONCURRENCY: usize = 6;
const MAX_REPLY: usize = 200_000;
const BACKOFF_MS: u128 = 60_000;
const BY_URL_FRESH: Duration = Duration::from_millis(30_000);
const FRAGMENT: &str = "fragment pr on PullRequest {\n  number title state isDraft additions deletions\n  reviewDecision\n  commits(last:1){nodes{commit{statusCheckRollup{\n    state\n    contexts(first:0){\n      checkRunCountsByState{state count}\n      statusContextCountsByState{state count}\n    }\n  }}}}\n}";
const GH_PR_FIELDS: &str = "number,title,state,isDraft,statusCheckRollup,reviewDecision,additions,deletions";

string_enum! {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum PrState {
        Open = "OPEN",
        Merged = "MERGED",
        Closed = "CLOSED",
        Draft = "DRAFT",
    }
}

impl PrState {
    fn from_github(state: &str, draft: bool) -> Self {
        match state {
            "MERGED" => PrState::Merged,
            "CLOSED" => PrState::Closed,
            _ if draft => PrState::Draft,
            _ => PrState::Open,
        }
    }
}

string_enum! {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub(crate) enum Review {
        Approved = "APPROVED",
        ChangesRequested = "CHANGES_REQUESTED",
        ReviewRequired = "REVIEW_REQUIRED",
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct Checks {
    passed: u64,
    failed: u64,
    pending: u64,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct PrStatus {
    number: u64,
    title: String,
    state: PrState,
    checks: Checks,
    review: Option<Review>,
    additions: u64,
    deletions: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Standing {
    Merged,
    Inactive,
    Error,
    Success,
    Warning,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tone {
    Success,
    Warning,
    Inactive,
    Merged,
}

/// A status chip's colour (`tw`, 350529928).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ChipColor {
    Merged,
    Inactive,
    Error,
    Warning,
    Success,
}

/// One pull request row under a session's peek.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct ChildPr {
    pub(crate) number: Option<u64>,
    pub(crate) label: String,
    pub(crate) draft: bool,
    pub(crate) diff: Option<(u64, u64)>,
    pub(crate) chips: Vec<(String, Option<ChipColor>)>,
    pub(crate) tone: Option<Tone>,
}

/// `cf` (350529663): the number a link names, else a numeric id.
fn link_number(href: &str, id: &str) -> Option<u64> {
    ["/pull/", "/-/merge_requests/"]
        .iter()
        .find_map(|marker| {
            let at = href.find(marker)? + marker.len();
            let digits: String = href[at..].chars().take_while(char::is_ascii_digit).collect();
            digits.parse().ok()
        })
        .or_else(|| id.bytes().all(|byte| byte.is_ascii_digit()).then(|| id.parse().ok()).flatten())
}

impl PrStatus {
    fn standing(&self) -> Standing {
        match self.state {
            PrState::Merged => Standing::Merged,
            PrState::Closed | PrState::Draft => Standing::Inactive,
            PrState::Open if self.checks.failed > 0 || self.review == Some(Review::ChangesRequested) => Standing::Error,
            PrState::Open if self.checks.pending == 0 && self.review != Some(Review::ReviewRequired) => Standing::Success,
            PrState::Open => Standing::Warning,
        }
    }

    /// `tw` (350529928): the chips after a pull request row.
    fn chips(&self) -> Vec<(String, Option<ChipColor>)> {
        match self.state {
            PrState::Merged => return vec![("merged".into(), Some(ChipColor::Merged))],
            PrState::Closed => return vec![("closed".into(), Some(ChipColor::Inactive))],
            _ => {}
        }
        let mut chips = Vec::new();
        let Checks { passed, failed, pending } = self.checks;
        let total = passed + failed + pending;
        if failed > 0 {
            chips.push((format!("\u{2718} {failed}/{total}"), Some(ChipColor::Error)));
        } else if pending > 0 {
            chips.push((format!("{passed}/{total}"), Some(ChipColor::Warning)));
        } else if total > 0 {
            chips.push(("\u{2714}".into(), Some(ChipColor::Success)));
        }
        match self.review {
            Some(Review::Approved) => chips.push(("approved".into(), Some(ChipColor::Success))),
            Some(Review::ChangesRequested) => chips.push(("\u{2718}".into(), Some(ChipColor::Error))),
            Some(Review::ReviewRequired) => chips.push(("needs review".into(), None)),
            None => {}
        }
        if chips.is_empty() && self.state != PrState::Draft {
            let colour = match self.tone() {
                Tone::Success => ChipColor::Success,
                Tone::Warning => ChipColor::Warning,
                Tone::Inactive => ChipColor::Inactive,
                Tone::Merged => ChipColor::Merged,
            };
            chips.push((self.state.as_str().to_lowercase(), Some(colour)));
        }
        chips
    }

    fn tone(&self) -> Tone {
        match self.standing() {
            Standing::Merged => Tone::Merged,
            Standing::Inactive => Tone::Inactive,
            Standing::Error | Standing::Warning => Tone::Warning,
            Standing::Success => Tone::Success,
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "number": self.number,
            "title": self.title,
            "state": self.state.as_str(),
            "checks": {"passed": self.checks.passed, "failed": self.checks.failed, "pending": self.checks.pending},
            "review": self.review.as_ref().map(Review::as_str),
            "additions": self.additions,
            "deletions": self.deletions,
        })
    }

    fn from_cache(value: &Value) -> Option<Self> {
        let object = value.as_object()?;
        let count = |value: Option<&Value>| value?.as_u64();
        let checks = object.get("checks")?.as_object()?;
        let state = match object.get("state")?.as_str()? {
            "OPEN" => PrState::Open,
            "MERGED" => PrState::Merged,
            "CLOSED" => PrState::Closed,
            "DRAFT" => PrState::Draft,
            _ => return None,
        };
        let review = match object.get("review")? {
            Value::Null => None,
            Value::String(decision) => Some(Review::parse(decision)?),
            _ => return None,
        };
        Some(PrStatus {
            number: count(object.get("number"))?,
            title: object.get("title")?.as_str()?.to_string(),
            state,
            checks: Checks {
                passed: count(checks.get("passed"))?,
                failed: count(checks.get("failed"))?,
                pending: count(checks.get("pending"))?,
            },
            review,
            additions: count(object.get("additions"))?,
            deletions: count(object.get("deletions"))?,
        })
    }

    fn from_view(reply: &Value) -> Option<Self> {
        let number = |key: &str| reply.get(key).and_then(Value::as_u64).unwrap_or(0);
        let mut checks = Checks::default();
        for check in reply.get("statusCheckRollup").and_then(Value::as_array).into_iter().flatten() {
            let conclusion = check.get("conclusion").filter(|value| !value.is_null()).or_else(|| check.get("state").filter(|value| !value.is_null()));
            let verdict = conclusion.map(|value| value.as_str().map(str::to_uppercase));
            let completed = check.get("status").and_then(Value::as_str).map(str::to_uppercase).as_deref() == Some("COMPLETED");
            match verdict.as_ref().map(|verdict| verdict.as_deref()) {
                Some(Some("SUCCESS" | "NEUTRAL" | "SKIPPED")) => checks.passed += 1,
                Some(Some("FAILURE" | "ERROR")) => checks.failed += 1,
                None | Some(Some("ACTION_REQUIRED" | "PENDING" | "EXPECTED")) => checks.pending += 1,
                _ if !completed => checks.pending += 1,
                _ => checks.failed += 1,
            }
        }
        Some(PrStatus {
            number: number("number"),
            title: reply.get("title").and_then(Value::as_str).unwrap_or_default().to_string(),
            state: PrState::from_github(reply.get("state").and_then(Value::as_str).unwrap_or_default(), reply.get("isDraft").and_then(Value::as_bool) == Some(true)),
            checks,
            review: reply.get("reviewDecision").and_then(Value::as_str).and_then(Review::parse),
            additions: number("additions"),
            deletions: number("deletions"),
        })
    }

    fn from_node(node: &Value) -> Option<Self> {
        let object = node.as_object()?;
        let count = |value: Option<&Value>| value?.as_u64();
        let number = count(object.get("number"))?;
        let title = object.get("title")?.as_str()?.to_string();
        let state = object.get("state")?.as_str()?;
        let draft = object.get("isDraft")?.as_bool()?;
        let review = match object.get("reviewDecision")? {
            Value::Null => None,
            Value::String(decision) => Review::parse(decision),
            _ => return None,
        };
        let additions = count(object.get("additions"))?;
        let deletions = count(object.get("deletions"))?;
        let nodes = object.get("commits")?.as_object()?.get("nodes")?.as_array()?;
        let mut rollups = Vec::with_capacity(nodes.len());
        for node in nodes {
            rollups.push(match node {
                Value::Null => None,
                Value::Object(node) => {
                    let rollup = node.get("commit")?.as_object()?.get("statusCheckRollup")?;
                    match rollup {
                        Value::Null => None,
                        Value::Object(rollup) => match rollup.get("contexts")? {
                            Value::Null => Some((None, None)),
                            Value::Object(contexts) => Some((state_counts(contexts.get("checkRunCountsByState")?)?, state_counts(contexts.get("statusContextCountsByState")?)?)),
                            _ => return None,
                        },
                        _ => return None,
                    }
                }
                _ => return None,
            });
        }
        let (runs, contexts) = rollups.into_iter().next().flatten().unwrap_or((None, None));
        let mut checks = Checks::default();
        for (state, count) in runs.unwrap_or_default() {
            match state.as_str() {
                "SUCCESS" | "NEUTRAL" | "SKIPPED" => checks.passed += count,
                "FAILURE" | "CANCELLED" | "TIMED_OUT" | "STALE" | "STARTUP_FAILURE" => checks.failed += count,
                "ACTION_REQUIRED" | "IN_PROGRESS" | "QUEUED" | "PENDING" | "WAITING" | "REQUESTED" | "COMPLETED" => checks.pending += count,
                _ => checks.failed += count,
            }
        }
        for (state, count) in contexts.unwrap_or_default() {
            match state.as_str() {
                "SUCCESS" => checks.passed += count,
                "FAILURE" | "ERROR" => checks.failed += count,
                _ => checks.pending += count,
            }
        }
        Some(PrStatus { number, title, state: PrState::from_github(state, draft), checks, review, additions, deletions })
    }

    fn same_news(&self, other: &PrStatus) -> bool {
        self.state == other.state
            && self.title == other.title
            && self.review == other.review
            && self.checks == other.checks
            && self.additions == other.additions
            && self.deletions == other.deletions
    }
}

fn state_counts(value: &Value) -> Option<Option<Vec<(String, u64)>>> {
    match value {
        Value::Null => Some(None),
        Value::Array(entries) => {
            let mut counts = Vec::with_capacity(entries.len());
            for entry in entries {
                counts.push((entry.get("state")?.as_str()?.to_string(), entry.get("count")?.as_u64()?));
            }
            Some(Some(counts))
        }
        _ => None,
    }
}

#[derive(Clone, Default, Debug)]
pub struct RowPr {
    pub links: Vec<String>,
    pub waiting: bool,
    pub self_driving: bool,
    pub claude_idle: bool,
    pub review_order: f64,
    pub section: Option<usize>,
    pub tone: Option<Tone>,
    pub attention: bool,
}

fn unique_links(rows: &[ViewRow]) -> Vec<String> {
    let mut seen = HashSet::new();
    rows.iter().flat_map(|row| row.pr.links.iter()).filter(|href| seen.insert(href.as_str())).cloned().collect()
}

fn cadence(focused: bool, idle: Duration) -> u128 {
    let idle = idle.as_millis();
    if focused {
        if idle < 30_000 {
            15_000
        } else if idle < 300_000 {
            60_000
        } else {
            180_000
        }
    } else if idle < 30_000 {
        60_000
    } else if idle < 600_000 {
        300_000
    } else if idle < 3_600_000 {
        900_000
    } else {
        1_800_000
    }
}

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_millis())
}

type Answers = Vec<(String, Option<PrStatus>)>;

pub(crate) struct FleetPrs {
    statuses: Vec<(String, Option<PrStatus>)>,
    last_fetch_ms: u128,
    focused: bool,
    last_interaction: Instant,
    answers_tx: mpsc::Sender<Answers>,
    answers: mpsc::Receiver<Answers>,
    persisted: String,
}

impl FleetPrs {
    pub(crate) fn new() -> Self {
        let (answers_tx, answers) = mpsc::channel();
        Self {
            statuses: load_cache(),
            last_fetch_ms: 0,
            focused: true,
            last_interaction: Instant::now(),
            answers_tx,
            answers,
            persisted: String::new(),
        }
    }

    pub(crate) fn note_interaction(&mut self) {
        self.last_interaction = Instant::now();
    }

    pub(crate) fn note_focus(&mut self, focused: bool) {
        self.focused = focused;
    }

    fn get(&self, href: &str) -> Option<&PrStatus> {
        self.statuses.iter().find(|(known, _)| known == href).and_then(|(_, status)| status.as_ref())
    }

    /// `Qr` (350529928): the peek's pull request rows for a session's
    /// `children`, the most urgent open one first.
    pub(crate) fn child_statuses(&self, children: &[(String, String)]) -> Vec<ChildPr> {
        let mut rows: Vec<(u8, ChildPr)> = children
            .iter()
            .filter(|(_, href)| !href.chars().any(|ch| matches!(ch as u32, 0x00..=0x1f | 0x7f..=0x9f)))
            .map(|(id, href)| {
                let status = self.get(href);
                let rank = status.filter(|status| status.state == PrState::Open).map_or(0, |status| match status.standing() {
                    Standing::Error => 3,
                    Standing::Warning => 2,
                    Standing::Success => 1,
                    _ => 0,
                });
                let row = ChildPr {
                    number: status.map(|status| status.number).or_else(|| link_number(href, id)),
                    label: status.map(|status| status.title.clone()).unwrap_or_default(),
                    draft: status.is_some_and(|status| status.state == PrState::Draft),
                    diff: status
                        .filter(|status| !matches!(status.state, PrState::Merged | PrState::Closed))
                        .map(|status| (status.additions, status.deletions)),
                    chips: status.map(PrStatus::chips).unwrap_or_default(),
                    tone: status.map(PrStatus::tone),
                };
                (rank, row)
            })
            .collect();
        rows.sort_by_key(|(rank, _)| std::cmp::Reverse(*rank));
        rows.into_iter().map(|(_, row)| row).collect()
    }

    pub(crate) fn load(&mut self, rows: &mut [ViewRow]) {
        let links = unique_links(rows);
        let wanted: Vec<String> = links
            .iter()
            .filter(|href| !matches!(self.get(href).map(|status| status.state), Some(PrState::Merged | PrState::Closed)))
            .cloned()
            .collect();
        let now = now_ms();
        if !wanted.is_empty() && now.saturating_sub(self.last_fetch_ms) >= cadence(self.focused, self.last_interaction.elapsed()) {
            self.last_fetch_ms = now;
            let tx = self.answers_tx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(look_up(&wanted));
            });
        }
        let keep: HashSet<&str> = links.iter().map(String::as_str).collect();
        let before = self.statuses.len();
        self.statuses.retain(|(href, _)| keep.contains(href.as_str()));
        if self.statuses.len() != before {
            self.persist();
        }
        self.place(rows);
    }

    pub(crate) fn take_answers(&mut self, rows: &mut [ViewRow]) -> bool {
        let mut changed = false;
        while let Ok(answers) = self.answers.try_recv() {
            let news = answers.iter().any(|(href, answer)| {
                let known = self.statuses.iter().find(|(known, _)| known == href).and_then(|(_, status)| status.as_ref());
                match (known, answer) {
                    (Some(known), Some(answer)) => !known.same_news(answer),
                    (None, None) => false,
                    _ => true,
                }
            });
            if !news {
                continue;
            }
            for (href, answer) in answers {
                match self.statuses.iter_mut().find(|(known, _)| *known == href) {
                    Some(entry) if answer.is_some() => entry.1 = answer,
                    Some(_) => {}
                    None => self.statuses.push((href, answer)),
                }
            }
            changed = true;
            self.persist();
        }
        if changed {
            self.place(rows);
        }
        changed
    }

    fn place(&self, rows: &mut [ViewRow]) {
        for row in rows.iter_mut() {
            let statuses: Vec<Option<&PrStatus>> = row.pr.links.iter().map(|href| self.get(href)).collect();
            let rank = |status: &Option<&PrStatus>| match status {
                Some(status) if status.state == PrState::Open => match status.standing() {
                    Standing::Error => 3,
                    Standing::Warning => 2,
                    Standing::Success => 1,
                    _ => 0,
                },
                _ => 0,
            };
            let mut ranked: Vec<&Option<&PrStatus>> = statuses.iter().collect();
            ranked.sort_by_key(|status| std::cmp::Reverse(rank(*status)));
            row.pr.tone = ranked.iter().find_map(|status| status.map(PrStatus::tone));
            let terminal_outcome = matches!(row.state.as_str(), "failed" | "stopped");
            row.pr.attention = !row.busy && statuses.iter().flatten().any(|status| status.tone() == Tone::Warning);
            let review = !row.busy
                && !terminal_outcome
                && !row.pr.waiting
                && !row.pr.self_driving
                && statuses.iter().flatten().any(|status| {
                    status.state == PrState::Open
                        && match status.standing() {
                            Standing::Error => true,
                            Standing::Warning => status.review != Some(Review::Approved),
                            _ => false,
                        }
                });
            let all_merged = row.pr.claude_idle
                && !statuses.is_empty()
                && statuses.iter().all(|status| status.is_some_and(|status| status.state == PrState::Merged));
            let merged_done = !row.busy && !row.pr.waiting && !terminal_outcome && row.state != "done" && all_merged;
            row.pr.section = if review {
                Some(3)
            } else if merged_done {
                Some(2)
            } else {
                None
            };
        }
    }

    fn persist(&mut self) {
        let mut body = serde_json::Map::new();
        for (href, status) in &self.statuses {
            if let Some(status) = status {
                body.insert(href.clone(), status.to_json());
            }
        }
        let text = Value::Object(body).to_string();
        if text == "{}" || text == self.persisted {
            return;
        }
        self.persisted = text.clone();
        let _ = write_atomic(&cache_path(), text.as_bytes());
    }
}

fn cache_path() -> PathBuf {
    crate::config::config_dir().join("gh-pr-status-cache.json")
}

fn load_cache() -> Vec<(String, Option<PrStatus>)> {
    let Ok(text) = std::fs::read_to_string(cache_path()) else { return Vec::new() };
    let Ok(Value::Object(entries)) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    let mut dropped = 0;
    let mut statuses = Vec::with_capacity(entries.len());
    for (href, value) in entries {
        match PrStatus::from_cache(&value) {
            Some(status) => statuses.push((href, Some(status))),
            None => dropped += 1,
        }
    }
    if dropped > 0 {
        crate::skills::debug_log_line(&format!("loadPrStatusCache: dropped {dropped} malformed cache entries"));
    }
    statuses
}

fn write_atomic(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let temp = path.with_file_name(format!(".gh-pr-status-cache.json.{}.tmp", std::process::id()));
    std::fs::write(&temp, bytes)?;
    std::fs::rename(&temp, path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error
    })
}

struct PullUrl {
    url: String,
    host: String,
    owner: String,
    repo: String,
    number: u64,
}

fn pull_url(url: &str) -> Option<PullUrl> {
    static PULL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"^https://([\w.-]+)/([\w.-]+)/([\w.-]+)/pull/(\d+)\b").expect("valid regex"));
    let parts = PULL.captures(url)?;
    Some(PullUrl { url: url.to_string(), host: parts[1].into(), owner: parts[2].into(), repo: parts[3].into(), number: parts[4].parse().ok()? })
}

fn look_up(urls: &[String]) -> Answers {
    let (mut answers, unbatched) = batch(urls);
    for url in unbatched {
        let answer = by_url(&url);
        answers.push((url, answer));
    }
    answers
}

fn batch(urls: &[String]) -> (Answers, Vec<String>) {
    static ANY_PULL: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"/pull/\d+").expect("valid regex"));
    if urls.is_empty() || crate::config::essential_traffic_only() || crate::tui::pr_status::backing_off() {
        return (urls.iter().map(|url| (url.clone(), None)).collect(), Vec::new());
    }
    let mut pulls = Vec::new();
    let mut unbatched = Vec::new();
    for url in urls {
        match pull_url(url) {
            Some(pull) => pulls.push(pull),
            None if ANY_PULL.is_match(url) => unbatched.push(url.clone()),
            None => {}
        }
    }
    pulls.sort_by(|left, right| left.url.cmp(&right.url));
    let mut hosts: Vec<(String, Vec<PullUrl>)> = Vec::new();
    for pull in pulls {
        match hosts.iter_mut().find(|(host, _)| *host == pull.host) {
            Some((_, group)) => group.push(pull),
            None => hosts.push((pull.host.clone(), vec![pull])),
        }
    }
    let mut chunks: Vec<(String, Vec<PullUrl>)> = Vec::new();
    for (host, mut group) in hosts {
        while !group.is_empty() {
            let rest = group.split_off(group.len().min(BATCH_SIZE));
            chunks.push((host.clone(), std::mem::replace(&mut group, rest)));
        }
    }
    let next = Mutex::new(0usize);
    let results: Mutex<Vec<Option<Answers>>> = Mutex::new(vec![None; chunks.len()]);
    std::thread::scope(|scope| {
        for _ in 0..BATCH_CONCURRENCY.min(chunks.len()) {
            scope.spawn(|| loop {
                let index = {
                    let mut next = next.lock().unwrap_or_else(|poison| poison.into_inner());
                    let index = *next;
                    *next += 1;
                    index
                };
                let Some((host, chunk)) = chunks.get(index) else { break };
                let answers = query_chunk(host, chunk);
                results.lock().unwrap_or_else(|poison| poison.into_inner())[index] = Some(answers);
            });
        }
    });
    let answers = results.into_inner().unwrap_or_else(|poison| poison.into_inner()).into_iter().flatten().flatten().collect();
    (answers, unbatched)
}

fn query_chunk(host: &str, chunk: &[PullUrl]) -> Answers {
    static RATE_LIMIT: LazyLock<regex::Regex> = LazyLock::new(|| regex::Regex::new(r"(?i)rate limit").expect("valid regex"));
    let nothing = || chunk.iter().map(|pull| (pull.url.clone(), None)).collect::<Answers>();
    if crate::tui::pr_status::backing_off() {
        return nothing();
    }
    let mut aliases: Vec<(String, String)> = Vec::new();
    let mut repos: Vec<(String, Vec<&PullUrl>)> = Vec::new();
    for pull in chunk {
        let key = format!("{}/{}", pull.owner, pull.repo);
        match repos.iter_mut().find(|(known, _)| *known == key) {
            Some((_, group)) => group.push(pull),
            None => repos.push((key, vec![pull])),
        }
    }
    let selections: Vec<String> = repos
        .iter()
        .enumerate()
        .map(|(repo_index, (key, group))| {
            let (owner, name) = key.split_once('/').unwrap_or((key.as_str(), ""));
            let fields: Vec<String> = group
                .iter()
                .enumerate()
                .map(|(pull_index, pull)| {
                    let alias = format!("p{repo_index}_{pull_index}");
                    aliases.push((alias.clone(), pull.url.clone()));
                    format!("{alias}: pullRequest(number: {}) {{ ...pr }}", pull.number)
                })
                .collect();
            format!("r{repo_index}: repository(owner:\"{owner}\", name:\"{name}\") {{ {} }}", fields.join(" "))
        })
        .collect();
    let query = format!("{FRAGMENT}\nquery {{ rateLimit{{cost remaining resetAt}} {} }}", selections.join(" "));
    let run = gh(&["api", "graphql", "--hostname", host, "--cache", "30s", "-F", "query=@-"], Some(&query), BATCH_TIMEOUT);
    let (stdout, stderr) = run.map(|(_, stdout, stderr)| (stdout, stderr)).unwrap_or_default();
    let over_cap = stdout.chars().count() > MAX_REPLY;
    let reply = if over_cap || stdout.trim().is_empty() { None } else { serde_json::from_str::<Value>(&stdout).ok() };
    let Some(data) = reply.as_ref().and_then(|reply| reply.get("data")).filter(|data| !data.is_null()) else {
        if over_cap {
            crate::skills::debug_log_line(&format!("[ghPrStatus] batch reply from {host} is over the cap of {MAX_REPLY} characters; keeping last-known"));
        } else if RATE_LIMIT.is_match(&stderr) || RATE_LIMIT.is_match(&stdout) {
            crate::tui::pr_status::back_off_until(now_ms() + BACKOFF_MS);
            crate::skills::debug_log_at("WARN", &format!("[ghPrStatus] GitHub rate-limited on {host}; backing off 60s"));
        } else {
            crate::skills::debug_log_line(&format!("[ghPrStatus] batch query failed on {host}; keeping last-known"));
        }
        return nothing();
    };
    if let Some(limit) = data.get("rateLimit").filter(|limit| limit.is_object()) {
        if limit.get("remaining").and_then(Value::as_f64).is_some_and(|remaining| remaining < 50.0) {
            let reset = limit
                .get("resetAt")
                .and_then(Value::as_str)
                .and_then(|reset| chrono::DateTime::parse_from_rfc3339(reset).ok())
                .map(|reset| reset.timestamp_millis().max(0) as u128);
            crate::tui::pr_status::back_off_until(reset.unwrap_or_else(|| now_ms() + BACKOFF_MS));
        }
    }
    let mut answers: Answers = Vec::with_capacity(chunk.len());
    if let Some(data) = data.as_object() {
        for (key, repository) in data {
            let Some(repository) = repository.as_object().filter(|repository| key.starts_with('r') && !repository.contains_key("cost")) else { continue };
            for (alias, node) in repository {
                let Some((_, url)) = aliases.iter().find(|(known, _)| known == alias) else { continue };
                let status = PrStatus::from_node(node);
                if status.is_none() && !node.is_null() {
                    crate::skills::debug_log_line(&format!("[ghPrStatus] a PR in the batch reply from {host} has an unexpected shape; keeping its last-known status"));
                }
                answers.push((url.clone(), status));
            }
        }
    }
    for (_, url) in &aliases {
        if !answers.iter().any(|(known, _)| known == url) {
            answers.push((url.clone(), None));
        }
    }
    answers
}

fn by_url(url: &str) -> Option<PrStatus> {
    type Memo = HashMap<String, (Option<PrStatus>, Instant, bool)>;
    static MEMO: LazyLock<Mutex<Memo>> = LazyLock::new(Default::default);
    let memo = || MEMO.lock().unwrap_or_else(|poison| poison.into_inner());
    if crate::config::essential_traffic_only() || crate::tui::pr_status::backing_off() {
        return None;
    }
    {
        let mut known = memo();
        if let Some((status, at, refreshing)) = known.get_mut(url) {
            if at.elapsed() > BY_URL_FRESH && !*refreshing {
                *refreshing = true;
                let url = url.to_string();
                std::thread::spawn(move || {
                    let status = view(&url);
                    MEMO.lock().unwrap_or_else(|poison| poison.into_inner()).insert(url, (status, Instant::now(), false));
                });
            }
            return status.clone();
        }
    }
    let status = view(url);
    memo().insert(url.to_string(), (status.clone(), Instant::now(), false));
    status
}

fn view(url: &str) -> Option<PrStatus> {
    let (code, stdout, _) = gh(&["pr", "view", url, "--json", GH_PR_FIELDS], None, VIEW_TIMEOUT)?;
    if code != Some(0) || stdout.trim().is_empty() {
        return None;
    }
    PrStatus::from_view(&serde_json::from_str::<Value>(&stdout).ok()?)
}

fn gh(args: &[&str], input: Option<&str>, timeout: Duration) -> Option<(Option<i32>, String, String)> {
    let mut child = crate::platform::command("gh")
        .args(args)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    if let (Some(input), Some(mut stdin)) = (input, child.stdin.take()) {
        let input = input.to_string();
        std::thread::spawn(move || {
            let _ = stdin.write_all(input.as_bytes());
        });
    }
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        })
    };
    let stdout = read(child.stdout.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let stderr = read(child.stderr.take().map(|pipe| Box::new(pipe) as Box<dyn Read + Send>));
    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    Some((code, stdout.join().unwrap_or_default(), stderr.join().unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standings_follow_checks_and_review() {
        let status = |state, failed, pending, review| PrStatus {
            number: 1,
            title: "t".into(),
            state,
            checks: Checks { passed: 1, failed, pending },
            review,
            additions: 0,
            deletions: 0,
        };
        assert_eq!(status(PrState::Open, 1, 0, None).standing(), Standing::Error);
        assert_eq!(status(PrState::Open, 0, 0, None).standing(), Standing::Success);
        assert_eq!(status(PrState::Open, 0, 0, Some(Review::ReviewRequired)).standing(), Standing::Warning);
        assert_eq!(status(PrState::Open, 0, 1, None).tone(), Tone::Warning);
        assert_eq!(status(PrState::Draft, 0, 0, None).tone(), Tone::Inactive);
        assert_eq!(status(PrState::Merged, 0, 0, None).tone(), Tone::Merged);
    }

    #[test]
    fn cache_entries_round_trip() {
        let entry = json!({"number": 7, "title": "Fix", "state": "OPEN", "checks": {"passed": 2, "failed": 0, "pending": 1}, "review": "APPROVED", "additions": 3, "deletions": 4});
        let status = PrStatus::from_cache(&entry).expect("well-formed entry");
        assert_eq!(status.to_json(), entry);
        assert!(PrStatus::from_cache(&json!({"number": 7})).is_none());
    }

    #[test]
    fn batch_nodes_count_rollup_states() {
        let node = json!({"number": 7, "title": "Fix", "state": "OPEN", "isDraft": false, "reviewDecision": null, "additions": 1, "deletions": 2,
            "commits": {"nodes": [{"commit": {"statusCheckRollup": {"state": "PENDING", "contexts": {
                "checkRunCountsByState": [{"state": "SUCCESS", "count": 2}, {"state": "IN_PROGRESS", "count": 1}],
                "statusContextCountsByState": [{"state": "FAILURE", "count": 1}]}}}}]}});
        let status = PrStatus::from_node(&node).expect("well-formed node");
        assert_eq!(status.checks, Checks { passed: 2, failed: 1, pending: 1 });
        assert!(PrStatus::from_node(&json!({"number": 7})).is_none());
    }

    #[test]
    fn view_replies_count_rollup_entries() {
        let reply = json!({"number": 3, "title": "T", "state": "OPEN", "isDraft": true, "reviewDecision": "",
            "statusCheckRollup": [{"conclusion": "SUCCESS"}, {"status": "IN_PROGRESS", "conclusion": ""}, {"state": "ERROR"}, {}],
            "additions": 5, "deletions": 6});
        let status = PrStatus::from_view(&reply).expect("reply");
        assert_eq!(status.state, PrState::Draft);
        assert_eq!(status.checks, Checks { passed: 1, failed: 1, pending: 2 });
        assert_eq!(status.review, None);
    }

    #[test]
    fn cadence_slows_when_unfocused_and_idle() {
        assert_eq!(cadence(true, Duration::from_secs(1)), 15_000);
        assert_eq!(cadence(true, Duration::from_secs(400)), 180_000);
        assert_eq!(cadence(false, Duration::from_secs(1)), 60_000);
        assert_eq!(cadence(false, Duration::from_secs(4000)), 1_800_000);
    }
}
