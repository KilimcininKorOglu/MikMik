use std::collections::{HashMap, HashSet};
use crate::platform::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use super::artifact::{artifact_url, slug_of};
use super::artifact_frame::{clean, page_title, published_at, unviewed_refusal, viewed_version};
use crate::permissions::{Denial, Mode};

const PROBE_TIMEOUT: Duration = Duration::from_secs(15);
const TITLE_SCAN_BYTES: usize = 32_768;
const MAP_CAP: usize = 64;
const SCRATCH_NOTE: &str = "in this session's scratch folder";
const REDEPLOY_REASON: &str = "Redeploy of an artifact already published this session";
const PLAN_REASON: &str = "Publishing from plan mode moves plan content to a web-reachable page \u{2014} approval must come from the user, not the auto-permission classifier";
const PLAN_REFUSAL: &str = "Publishing from plan mode needs a consent surface, and no one can answer the prompt in this session. Keep planning in the plan file and raise open choices with the user in chat; do not retry the publish in this session.";
const PLAN_REFUSAL_REASON: &str = "Plan-mode publish egress requires a live human consent surface";
const STALE_REASON: &str = "this session has not read or published this artifact";
const TYPE_URL_UNAVAILABLE: &str = "creating an Artifact from an Artifact type (`type_url`) is not available in this session \u{2014} remove `type_url`";
const TYPE_URL_BAD: &str = "`type_url` is not an Artifact URL Claude can create from. Use the Artifact type's claude.ai URL.";
const TYPE_PLAN_REFUSAL: &str = "Creating an Artifact from plan mode needs a consent surface, and no one can answer the prompt in this session. Raise it with the user in chat; do not retry in this session.";
const AUTHORED_BY_OTHERS: &str = "<artifact-content-authored-by-others/>\n";
const SANDBOX_SIGN_IN: &str = "Artifacts can't accept a person's own sign-in from an Anthropic-hosted sandbox";
const SANDBOX_REFUSED: &str = "Artifacts refused this sign-in because Claude Code is using a person's own login or token inside an Anthropic-hosted sandbox with restricted network access. That doesn't show whether any artifact exists or who can open it. The user can remove the login or token they added and let the cloud session make the call under its own sign-in, or run Claude Code outside the sandbox. Tell the user, and don't retry or try another way from this session";
const OTHER_ORGANIZATION: &str = "this Artifact is in another of the user's organizations, or one they are no longer part of, not the one this session is signed in to \u{2014} nothing in this session can reach it until the user runs /login and signs in to that organization, if they still can. If it is in a personal account whose data the user has since moved, they can look for a copy among their Artifacts in the organization the data went to, which may be this one";
pub(super) const DELETE_PIN: &str = "__artifactDeletePin";
pub(super) const USER_ONLY_ASK: &str = "__artifactUserOnlyConsentAsk";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn capped<V>(map: &mut HashMap<String, V>, key: String, value: V) {
    if map.len() >= MAP_CAP && !map.contains_key(&key) {
        map.clear();
    }
    map.insert(key, value);
}

fn action(input: &Value) -> &str {
    input.get("action").and_then(Value::as_str).unwrap_or("publish")
}

fn key(input: &Value) -> String {
    input.to_string()
}

fn resolve(cwd: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    super::normalize(&if path.is_absolute() { path.to_path_buf() } else { cwd.join(path) })
}

#[derive(Debug, Clone)]
struct Share {
    mode: String,
    shared_live: bool,
    role: Option<String>,
    title: Option<String>,
    external: bool,
    probe_failed: bool,
    probe_error: Option<String>,
    writers: Writers,
    outside_audience: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct Writers {
    pub cowritten: bool,
    pub authored_by_others: bool,
    pub outside_writer: Option<bool>,
}

static SHARES: LazyLock<Mutex<HashMap<String, Share>>> = LazyLock::new(Mutex::default);

fn share(slug: &str) -> Option<Share> {
    lock(&SHARES).get(slug).cloned()
}

fn file_share(shares: &mut HashMap<String, Share>, slug: &str, share: Share) {
    if shares.len() >= MAP_CAP * 4 && !shares.contains_key(slug) {
        shares.clear();
    }
    shares.insert(slug.to_string(), share);
}

pub(super) fn note_writers(slug: &str, boot: &serde_json::Map<String, Value>) -> Writers {
    let flag = |key: &str| boot.get(key).and_then(Value::as_bool);
    let mut shares = lock(&SHARES);
    let earlier = shares.get(slug).map(|share| share.writers).unwrap_or_default();
    let mut writers = earlier;
    writers.cowritten |= flag("cowritten") == Some(true);
    writers.authored_by_others |= flag("authoredByOthers") == Some(true);
    if let Some(outside) = flag("outsideWriter").filter(|_| earlier.outside_writer != Some(true)) {
        writers.outside_writer = Some(outside);
    }
    if writers != earlier {
        let share = shares.get(slug).cloned().unwrap_or_else(|| Share {
            mode: "owner".into(),
            shared_live: false,
            role: None,
            title: None,
            external: false,
            probe_failed: false,
            probe_error: None,
            writers: Writers::default(),
            outside_audience: None,
        });
        file_share(&mut shares, slug, Share { writers, ..share });
    }
    writers
}

fn share_mode(mode: Option<&str>, shared: Option<&str>) -> (String, bool) {
    let live = shared.unwrap_or("").is_empty();
    match mode.unwrap_or("") {
        "" | "owner" => ("owner".into(), false),
        mode @ ("users" | "org" | "agent_scoped") => (mode.into(), live),
        "public" => ("public".into(), true),
        "external" => ("users".into(), live),
        _ => ("unknown".into(), true),
    }
}

fn role_of(role: Option<&str>) -> Option<String> {
    match role? {
        "" => None,
        role @ ("owner" | "writer" | "reader" | "commenter" | "viewer") => Some(role.into()),
        _ => Some("unknown".into()),
    }
}

fn probe_error(answer: &Result<super::artifact::Answer, String>) -> &'static str {
    static UUID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap());
    let answer = match answer {
        Err(error) if error == super::artifact::NO_LOGIN => return "no_auth",
        Err(_) => return "boot_request_error",
        Ok(answer) => answer,
    };
    let field = |key: &str| answer.data.get(key).and_then(Value::as_str);
    match answer.status {
        404 => "boot_404",
        403 if field("error").is_some() && field("reason") == Some("org_mismatch") && field("owner_org").is_some_and(|org| UUID.is_match(org)) => "boot_org_mismatch",
        403 if answer.data.as_str().is_some_and(|text| text.trim_start().starts_with(SANDBOX_SIGN_IN)) => "boot_403_restricted_sandbox",
        403 if field("reason") == Some("agent_not_added") => "boot_403_agent_not_added",
        403 if field("reason") == Some("agent_owned") => "boot_403_agent_owned",
        403 if answer.data.get("request_access").is_some_and(|value| !value.is_null() && value != &Value::Bool(false)) => "boot_403_request_access",
        status if !(200..300).contains(&status) => "boot_failed",
        _ => "boot_incomplete",
    }
}

async fn probe(slug: &str, read_back: bool) {
    let path = format!("/api/frame/{slug}?via=model_read&bk=probe{}&audience=outside", if read_back { "&readback=1" } else { "" });
    let answer = super::artifact::frame_send(reqwest::Method::GET, &path, None, &[], PROBE_TIMEOUT).await;
    let boot = answer.as_ref().ok().filter(|answer| (200..300).contains(&answer.status)).and_then(|answer| {
        let data = answer.data.as_object()?.clone();
        let text = |key: &str| data.get(key).and_then(Value::as_str).filter(|text| !text.is_empty());
        let public = text("mode") == Some("public") || text("kind") == Some("public");
        text("ver")?;
        let token = text("assetToken").is_some();
        (token || public).then_some((data, !token))
    });
    if let Some((data, _)) = &boot {
        note_writers(slug, data);
    }
    let mut shares = lock(&SHARES);
    let earlier = shares.get(slug).cloned();
    let writers = earlier.as_ref().map(|share| share.writers).unwrap_or_default();
    let share = match boot {
        None => Share {
            mode: earlier.as_ref().map_or_else(|| "owner".into(), |share| share.mode.clone()),
            shared_live: earlier.as_ref().is_some_and(|share| share.shared_live),
            role: earlier.as_ref().and_then(|share| share.role.clone()),
            title: earlier.as_ref().and_then(|share| share.title.clone()),
            external: earlier.as_ref().is_some_and(|share| share.external),
            probe_failed: true,
            probe_error: Some(probe_error(&answer).to_string()),
            writers,
            outside_audience: earlier.as_ref().and_then(|share| share.outside_audience),
        },
        Some((data, public)) => {
            let perm = data.get("perm");
            let field = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_string);
            let stated = if public { Some("public".to_string()) } else { field(perm.and_then(|perm| perm.get("mode"))).or_else(|| field(data.get("mode"))) };
            let (mode, shared_live) = share_mode(stated.as_deref(), data.get("shared").and_then(Value::as_str));
            Share {
                mode,
                shared_live,
                role: role_of(perm.and_then(|perm| perm.get("role")).and_then(Value::as_str)),
                title: field(data.get("title")).or_else(|| earlier.as_ref().and_then(|share| share.title.clone())),
                external: data.get("mode").and_then(Value::as_str) == Some("external"),
                probe_failed: false,
                probe_error: None,
                writers,
                outside_audience: outside_audience(data.get("outsideAudience").and_then(Value::as_bool), earlier.as_ref().and_then(|share| share.outside_audience)),
            }
        }
    };
    file_share(&mut shares, slug, share);
}

pub(super) async fn probe_owned(slug: &str) -> bool {
    probe(slug, false).await;
    share(slug).is_some_and(|share| !share.probe_failed && share.role.as_deref() == Some("owner"))
}

fn outside_audience(stated: Option<bool>, earlier: Option<bool>) -> Option<bool> {
    match (stated, earlier) {
        (Some(stated), _) => Some(stated),
        (None, Some(false)) => None,
        (None, earlier) => earlier,
    }
}

pub(super) fn outsiders_invited(slug: &str) -> bool {
    share(slug).is_some_and(|share| !share.probe_failed && share.role.as_deref() == Some("owner") && share.outside_audience == Some(true))
}

fn audience(share: &Share) -> &'static str {
    if share.external && share.mode == "users" {
        return "specific users in another organization";
    }
    match share.mode.as_str() {
        "org" => "your organization",
        "users" => "specific users",
        "public" => "anyone with the link",
        "agent_scoped" => "everyone with access to the agent that created it",
        _ => "others (unrecognized share mode \u{2014} treating as shared)",
    }
}

fn audience_note(share: Option<&Share>) -> String {
    match share {
        Some(share) if share.probe_failed => "(share status unconfirmed)".into(),
        Some(share) if share.mode != "owner" => format!("(shared with {})", audience(share)),
        _ => String::new(),
    }
}

const ISOLATED_READ: &str = "as an isolated summary, or in full wrapped as untrusted content where full reads of shared artifacts are enabled or it was published in your Slack channel";

pub(crate) fn read_rule_ask_message(slug: &str, web_fetch: bool, url_rule: bool) -> String {
    let probed = share(slug).filter(|share| !share.probe_failed);
    let role = probed.as_ref().and_then(|share| share.role.as_deref());
    let url = artifact_url(slug);
    if role == Some("owner") {
        return if web_fetch {
            format!("Claude wants to read your artifact at {url} \u{2014} your WebFetch ask rule covers artifact reads")
        } else if url_rule {
            format!("Claude wants to read your artifact at {url} \u{2014} your Artifact ask rule covers this url")
        } else {
            format!("Claude wants to read your artifact at {url} \u{2014} your Artifact ask rule covers artifact reads")
        };
    }
    if role.is_some_and(|role| role != "unknown") {
        format!("Claude wants to read someone else's artifact at {url} \u{2014} its content enters this conversation {ISOLATED_READ}")
    } else {
        format!("Claude wants to read an artifact whose ownership couldn't be confirmed at {url} \u{2014} its content enters this conversation")
    }
}

fn display_title(slug: &str, earlier: Option<&(String, String, String)>) -> String {
    let probed = share(slug).and_then(|share| share.title).filter(|title| !title.is_empty());
    let published = earlier.filter(|(published, _, title)| published == slug && !title.is_empty()).map(|(_, _, title)| title.clone());
    yg(&probed.or(published).unwrap_or_default())
}

#[derive(Debug, Clone, Default)]
pub struct Turn {
    pub origin: Option<String>,
    pub subagent: bool,
}

impl Turn {
    fn human(&self) -> bool {
        !self.subagent && self.origin.as_deref() == Some("human")
    }
}

#[derive(Debug, Clone, Default)]
struct Facts {
    turn: Turn,
    redirected: bool,
    unverified: bool,
    title: Option<String>,
    unreadable: bool,
    foreign: bool,
}

fn own_words_only<'a>(rows: impl IntoIterator<Item = &'a Value>, sid: &str) -> bool {
    let own = |origin: Option<&Value>, row: &Value, command_mode: Option<&str>| {
        let kind = origin.and_then(|origin| origin.get("kind")).and_then(Value::as_str);
        row.get("verifiedSlackHumanTurn") != Some(&Value::Bool(true))
            && command_mode != Some("task-notification")
            && (origin.is_none() || matches!(kind, Some("human" | "auto-continuation")))
    };
    let text = |row: &Value, key: &str| row.get(key).and_then(Value::as_str).map(str::to_string);
    for row in rows {
        if text(row, "sessionId").as_deref() != Some(sid) || row.get("isSidechain") == Some(&Value::Bool(true)) {
            continue;
        }
        match text(row, "type").as_deref() {
            Some("system") => {
                if matches!(text(row, "subtype").as_deref(), Some("compact_boundary" | "microcompact_boundary")) {
                    return false;
                }
            }
            Some("attachment") => {
                let attachment = &row["attachment"];
                match attachment.get("type").and_then(Value::as_str) {
                    Some("poll_events" | "teammate_mailbox") => return false,
                    Some("queued_command") if !own(attachment.get("origin"), attachment, attachment.get("commandMode").and_then(Value::as_str)) => return false,
                    _ => {}
                }
            }
            Some("user") => {
                let flag = |key: &str| row.get(key) == Some(&Value::Bool(true));
                if flag("isCompactSummary") || flag("replacesSpan") {
                    return false;
                }
                let tool_row = ["toolUseResult", "sourceToolAssistantUUID", "sourceToolUseID"].iter().any(|key| row.get(*key).is_some()) || flag("turnCompanion");
                let results_only = row["message"]["content"].as_array().is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|block| block.get("type").and_then(Value::as_str) == Some("tool_result")));
                if !tool_row && !results_only && !own(row.get("origin"), row, None) {
                    return false;
                }
            }
            _ => {}
        }
    }
    true
}

#[derive(Default)]
struct Held {
    rows: HashMap<String, Value>,
}

impl Held {
    fn note(&mut self, row: &Value) {
        let Some(uuid) = row.get("uuid").and_then(Value::as_str) else { return };
        if row.get("isSidechain") == Some(&Value::Bool(true)) {
            return;
        }
        let mut kept = serde_json::Map::new();
        for field in ["type", "subtype", "sessionId", "parentUuid", "origin", "verifiedSlackHumanTurn", "isCompactSummary", "replacesSpan", "turnCompanion"] {
            if let Some(value) = row.get(field) {
                kept.insert(field.into(), value.clone());
            }
        }
        for field in ["toolUseResult", "sourceToolAssistantUUID", "sourceToolUseID"] {
            if row.get(field).is_some() {
                kept.insert(field.into(), Value::Bool(true));
            }
        }
        if let Some(attachment) = row.get("attachment") {
            let picked: serde_json::Map<String, Value> =
                ["type", "origin", "commandMode", "verifiedSlackHumanTurn"].iter().filter_map(|field| Some((field.to_string(), attachment.get(*field)?.clone()))).collect();
            kept.insert("attachment".into(), Value::Object(picked));
        }
        let results_only = row["message"]["content"].as_array().is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|block| block.get("type").and_then(Value::as_str) == Some("tool_result")));
        if results_only {
            kept.insert("message".into(), serde_json::json!({"content": [{"type": "tool_result"}]}));
        }
        self.rows.insert(uuid.to_string(), Value::Object(kept));
    }

    fn chain(&self, leaf: Option<&str>) -> Vec<&Value> {
        let mut chain = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut next = leaf;
        while let Some(uuid) = next.filter(|uuid| seen.insert(*uuid)) {
            let Some(row) = self.rows.get(uuid) else { break };
            chain.push(row);
            next = row.get("parentUuid").and_then(Value::as_str);
        }
        chain.reverse();
        chain
    }
}

static HELD: LazyLock<Mutex<Held>> = LazyLock::new(Mutex::default);

pub fn note_row(row: &Value) {
    lock(&HELD).note(row);
}

pub fn reseed(rows: &[Value]) {
    let mut held = lock(&HELD);
    for row in rows {
        held.note(row);
    }
}

fn foreign_turns() -> bool {
    let Some(rt) = super::artifact_watch::session_runtime() else { return false };
    let sid = crate::feedback::drafts::session_id(&rt);
    let Some(leaf) = rt.session.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).as_ref().map(|session| session.record.last_uuid.clone()) else { return false };
    let held = lock(&HELD);
    !own_words_only(held.chain(leaf.as_deref()), &sid)
}

static FACTS: LazyLock<Mutex<HashMap<String, Facts>>> = LazyLock::new(Mutex::default);

fn source_roots(cwd: &Path, roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut dirs = vec![cwd.to_path_buf()];
    dirs.extend(roots.iter().cloned());
    dirs.extend(crate::scratchpad::current());
    dirs
}

fn scratch_pairs() -> Vec<PathBuf> {
    let Some(dir) = crate::scratchpad::current() else {
        return Vec::new();
    };
    match std::fs::symlink_metadata(&dir) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => vec![dir],
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
            let real = crate::platform::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
            vec![dir, real]
        }
        _ => Vec::new(),
    }
}

fn links(path: &Path, roots: &[PathBuf]) -> (bool, bool) {
    let Ok(meta) = crate::platform::lstat(path) else {
        return (false, false);
    };
    let leaf_link = meta.file_type().is_symlink();
    let identity = (!leaf_link).then(|| (meta.dev(), meta.ino()));
    let mut unverified = leaf_link;
    let mut hard_link = false;
    let resolved = crate::platform::canonicalize(path).and_then(crate::platform::stat);
    match resolved {
        Err(_) => unverified = true,
        Ok(target) => {
            if identity.is_some_and(|identity| identity != (target.dev(), target.ino())) || !target.is_file() {
                unverified = true;
            } else {
                hard_link = target.nlink() > 1;
                if !unverified {
                    unverified = linked_ancestor(path, roots);
                }
            }
        }
    }
    (unverified || hard_link, unverified)
}

fn linked_ancestor(path: &Path, roots: &[PathBuf]) -> bool {
    let mut known = Vec::new();
    for root in roots {
        known.push(root.clone());
        if let Ok(real) = crate::platform::canonicalize(root) {
            known.push(real);
        }
    }
    let Some(root) = known.iter().find(|root| path.starts_with(root)) else {
        return false;
    };
    let held = root.components().count();
    let parts: Vec<_> = path.components().collect();
    let mut walked = PathBuf::new();
    for (index, part) in parts.iter().enumerate().take(parts.len().saturating_sub(1)) {
        walked.push(part);
        if index < held {
            continue;
        }
        match std::fs::symlink_metadata(&walked) {
            Ok(meta) if meta.file_type().is_symlink() => return true,
            Ok(_) => {}
            Err(_) => return true,
        }
    }
    false
}

fn scan_title(path: &Path) -> (Option<String>, bool) {
    use std::io::Read;
    let mut buffer = vec![0u8; TITLE_SCAN_BYTES];
    let read = std::fs::File::open(path).and_then(|mut file| {
        let mut filled = 0;
        while filled < buffer.len() {
            let count = file.read(&mut buffer[filled..])?;
            if count == 0 {
                break;
            }
            filled += count;
        }
        Ok(filled)
    });
    match read {
        Ok(filled) => {
            let bytes = &buffer[..filled];
            let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
            (page_title(&String::from_utf8_lossy(bytes)), false)
        }
        Err(_) => (None, true),
    }
}

pub async fn prepare(input: &Value, cwd: &Path, roots: &[PathBuf], turn: Turn) {
    if super::artifact::switched_off_in(cwd) {
        return;
    }
    if matches!(action(input), "read" | "comments" | "reply" | "resolve" | "read_db" | "write_db" | "list_files" | "read_file" | "delete" | "resume_replies") {
        if let Some(slug) = input.get("url").and_then(Value::as_str).and_then(slug_of) {
            probe(&slug, matches!(action(input), "read" | "list_files")).await;
        }
        capped(&mut lock(&FACTS), key(input), Facts { turn, ..Facts::default() });
        return;
    }
    if action(input) != "publish" {
        return;
    }
    let Some(file_path) = input.get("file_path").and_then(Value::as_str) else {
        if let Some(slug) = input.get("type_url").and_then(Value::as_str).and_then(slug_of) {
            probe(&slug, false).await;
        }
        capped(&mut lock(&FACTS), key(input), Facts { turn, ..Facts::default() });
        return;
    };
    let path = resolve(cwd, file_path);
    let target = match input.get("url").and_then(Value::as_str) {
        Some(url) => slug_of(url),
        None => published_at(&path).and_then(|(_, url, _)| slug_of(&url)),
    };
    if let Some(slug) = &target {
        probe(slug, true).await;
    }
    let (redirected, unverified) = links(&path, &source_roots(cwd, roots));
    let markdown = extension(&path) == ".md";
    let (title, unreadable) = if markdown { (None, false) } else { scan_title(&path) };
    let facts = Facts { turn, redirected, unverified, title, unreadable, foreign: foreign_turns() };
    capped(&mut lock(&FACTS), key(input), facts);
}

fn extension(path: &Path) -> String {
    path.extension().map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase())).unwrap_or_default()
}

pub struct View<'a> {
    pub cwd: &'a Path,
    pub mode: Mode,
    pub can_prompt: bool,
    pub interactive: bool,
    pub outside: bool,
    pub edits_ask: bool,
    pub write_asks: &'a dyn Fn(&Path) -> bool,
}

pub enum Check {
    Allow(&'static str),
    Deny(Denial),
    Ask(Ask),
}

pub struct Ask {
    pub message: String,
    pub reason_type: &'static str,
    pub reason: String,
    pub approvable: bool,
}

impl Ask {
    pub fn refusal(&self) -> Denial {
        Denial {
            message: self.message.clone(),
            code: self.reason_type,
            kind: "user-rejected",
            reason_type: Some(self.reason_type),
            reason: Some(self.reason.clone()),
            transcript_reason_type: None,
            stream_reason_type: None,
            hook_source: None,
        }
    }
}

fn refusal(message: String, reason_type: &'static str, reason: &str) -> Denial {
    Denial {
        message,
        code: reason_type,
        kind: "user-rejected",
        reason_type: Some(reason_type),
        reason: Some(reason.to_string()),
        transcript_reason_type: Some(reason_type),
        stream_reason_type: Some(reason_type),
        hook_source: None,
    }
}

const CREATE_UNASKABLE: &str = "The user's organization requires a person to approve each new artifact, and nobody can be asked here: permission prompts are off or bypassed, or a schedule or a message from outside this session started this turn. Nothing was created or published. Tell the user they can ask for it themselves in a session that shows permission prompts, and don't retry in this turn.";
const CREATE_UNPROVABLE: &str = "The user's organization requires a person to approve each new artifact, and nobody can be asked here: this kind of session can't show that an answer came from a person. Nothing was created or published. Don't retry. Tell the user they can ask for it themselves in desktop Cowork, a claude.ai chat or an interactive Claude Code session (version 2.1.309 or later).";
const CREATE_REASON: &str = "Creating an artifact needs a person to approve it";

fn stdio_main(view: &View, turn: &Turn) -> bool {
    !view.interactive && !turn.subagent && crate::prompt_tool::name() == Some("stdio") && !job_session(&crate::env_registry::process_env)
}

fn job_session(get: crate::env_registry::Getter<'_>) -> bool {
    crate::env_registry::parse_bool(crate::env_registry::env_str_in(get, "CLAUDE_CODE_ACTION").as_deref())
        || crate::env_registry::js_truthy_in(get, "CLAUDE_JOB_DIR")
        || matches!(crate::env_registry::env_str_in(get, "CLAUDE_CODE_SESSION_KIND").as_deref(), Some("bg" | "daemon" | "daemon-worker"))
}

fn create_refusal(view: &View, turn: &Turn, new: bool) -> Option<Denial> {
    create_refusal_with(view, turn, new, main_rows)
}

fn main_rows() -> Vec<Value> {
    crate::mods::rows::transcript().map(|path| crate::mods::rows::conversation_rows(&path)).unwrap_or_default()
}

fn create_refusal_with(view: &View, turn: &Turn, new: bool, rows: impl FnOnce() -> Vec<Value>) -> Option<Denial> {
    // A prompt with no origin (an SDK message) has no decider origin.
    let origin = turn.origin.as_deref().filter(|kind| *kind != "sdk");
    let rows = if turn.subagent { Vec::new() } else { rows() };
    let unaskable = !view.can_prompt || view.mode == Mode::BypassPermissions;
    // `outsideOpened` (`U`, or a compacted turn an outsider started): a
    // channel message or another session's message started the turn.
    let outside = matches!(origin, Some("channel" | "peer")) || walk(&rows, |row, _| replaced_start(row).is_some_and(|start| start.by_outsider));
    // `t && !u`: a host's scheduled run started or joined this turn, and
    // the person's own words did not start it.
    let scheduled = !turn.human() && walk(&rows, |row, _| scheduled_trigger(origin_of(row)) || replaced_start(row).is_some_and(|start| start.by_scheduled_trigger));
    let not_a_person = new && stdio_main(view, turn) && (origin.is_some_and(|kind| kind != "human") || joined_by_plugin(&rows));
    if unaskable || (new && view.mode == Mode::DontAsk) || outside || scheduled || not_a_person {
        return Some(refusal(CREATE_UNASKABLE.into(), "safetyCheck", CREATE_REASON));
    }
    (new && !view.interactive && !stdio_main(view, turn)).then(|| refusal(CREATE_UNPROVABLE.into(), "safetyCheck", CREATE_REASON))
}

fn scheduled_trigger(origin: Option<&Value>) -> bool {
    origin.is_some_and(|origin| origin.get("kind").and_then(Value::as_str) == Some("task-notification") && origin.get("subkind").and_then(Value::as_str) == Some("scheduled-trigger"))
}

fn origin_of(row: &Value) -> Option<&Value> {
    match row.get("type").and_then(Value::as_str) {
        Some("attachment") => row["attachment"].get("origin"),
        _ => row.get("origin"),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplacedTurnStart {
    pub by_scheduled_trigger: bool,
    pub by_outsider: bool,
    pub joined_by_plugin: bool,
}

static REPLACED: LazyLock<Mutex<HashMap<String, ReplacedTurnStart>>> = LazyLock::new(Mutex::default);

pub fn note_replaced_turn_start(summary_uuid: &str, start: ReplacedTurnStart) {
    capped(&mut lock(&REPLACED), summary_uuid.to_string(), start);
}

pub fn replaced_turn_start(rows: &[Value]) -> ReplacedTurnStart {
    let by_outsider = walk(rows, |row, queued| {
        (!queued && origin_of(row).and_then(|origin| origin.get("kind")).and_then(Value::as_str).is_some_and(|kind| matches!(kind, "channel" | "peer")))
            || replaced_start(row).is_some_and(|start| start.by_outsider)
    });
    let by_human = walk(rows, |row, queued| !queued && row.get("isCompactSummary") != Some(&Value::Bool(true)) && origin_of(row).and_then(|origin| origin.get("kind")).and_then(Value::as_str) == Some("human") && row.get("toolUseResult").is_none());
    let by_scheduled_trigger = !by_human && walk(rows, |row, _| scheduled_trigger(origin_of(row)) || replaced_start(row).is_some_and(|start| start.by_scheduled_trigger));
    ReplacedTurnStart { by_scheduled_trigger, by_outsider, joined_by_plugin: joined_by_plugin(rows) }
}

pub(crate) fn replaced_start(row: &Value) -> Option<ReplacedTurnStart> {
    if row.get("isCompactSummary") != Some(&Value::Bool(true)) {
        return None;
    }
    let uuid = row.get("uuid").and_then(Value::as_str)?;
    lock(&REPLACED).get(uuid).copied()
}

fn walk(rows: &[Value], test: impl Fn(&Value, bool) -> bool) -> bool {
    for row in rows.iter().rev() {
        match row.get("type").and_then(Value::as_str) {
            Some("attachment") => {
                let attachment = &row["attachment"];
                if attachment.get("type").and_then(Value::as_str) != Some("queued_command") {
                    continue;
                }
                if test(row, true) {
                    return true;
                }
                let person = match attachment.pointer("/origin/kind").and_then(Value::as_str) {
                    None => attachment.get("commandMode").and_then(Value::as_str) == Some("prompt"),
                    Some("human") => true,
                    Some("auto-continuation") => attachment.get("isMeta") != Some(&Value::Bool(true)),
                    Some(_) => false,
                };
                if person {
                    return false;
                }
            }
            Some("user") => {
                let answers_tool = ["toolUseResult", "sourceToolAssistantUUID", "sourceToolUseID"].iter().any(|key| row.get(*key).is_some_and(|value| !value.is_null()))
                    || row.get("turnCompanion") == Some(&Value::Bool(true));
                if answers_tool || row.get("isCompactSummary") == Some(&Value::Bool(true)) {
                    if test(row, false) {
                        return true;
                    }
                    continue;
                }
                return test(row, false);
            }
            _ => {}
        }
    }
    false
}

fn joined_by_plugin(rows: &[Value]) -> bool {
    walk(rows, |row, queued| {
        (queued && row.pointer("/attachment/origin/kind").and_then(Value::as_str) == Some("plugin")) || replaced_start(row).is_some_and(|start| start.joined_by_plugin)
    })
}

static DECISIONS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Mutex::default);

pub fn note_decision(tool_use_id: &str, source: &str) {
    capped(&mut lock(&DECISIONS), tool_use_id.to_string(), source.to_string());
}

pub(super) fn create_confirmed(markers: &Value, tool_use_id: &str) -> bool {
    let source = lock(&DECISIONS).remove(tool_use_id);
    markers.get(USER_ONLY_ASK) == Some(&Value::Bool(true)) && matches!(source.as_deref(), Some("user_temporary" | "user_permanent"))
}

fn publish_target(cwd: &Path, input: &Value) -> Option<String> {
    match input.get("url").and_then(Value::as_str) {
        Some(url) => slug_of(url),
        None => published_at(&resolve(cwd, input.get("file_path").and_then(Value::as_str)?)).and_then(|(_, url, _)| slug_of(&url)),
    }
}

fn publish_notice(input: &Value, target: Option<&str>) -> Option<String> {
    let notice = crate::policy_limits::artifact_create_notice()?;
    let typed = input.get("type_url").and_then(Value::as_str).is_some();
    let confirmed = target.and_then(share).is_some_and(|share| !share.probe_failed);
    (typed || !confirmed).then_some(notice)
}

pub fn bypass_refusal(cwd: &Path, input: &Value) -> Option<Denial> {
    if action(input) != "publish" || super::artifact::switched_off_in(cwd) {
        return None;
    }
    // A create from a type is refused by its own gates first.
    if let Some(type_url) = input.get("type_url").and_then(Value::as_str) {
        if !super::artifact_def::GATES.type_create || slug_of(type_url).is_none() {
            return None;
        }
    }
    let target = if input.get("file_path").and_then(Value::as_str).is_some() { publish_target(cwd, input) } else { None };
    publish_notice(input, target.as_deref())?;
    Some(refusal(CREATE_UNASKABLE.into(), "safetyCheck", CREATE_REASON))
}

#[derive(Debug, Clone)]
pub struct Card {
    pub question: String,
    pub lines: Vec<String>,
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Asked {
    pub card: Option<Card>,
    pub always_allow: bool,
    pub vetoed: bool,
    pub default_no: bool,
    pending: Option<String>,
    dirs: Vec<PathBuf>,
    db_writes: bool,
    markers: Value,
}

static ASKED: LazyLock<Mutex<HashMap<String, Asked>>> = LazyLock::new(Mutex::default);
static CONSENTED: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Mutex::default);
static DB_WRITES_APPROVED: Mutex<bool> = Mutex::new(false);

pub(super) fn account_changed() {
    lock(&SHARES).clear();
    lock(&FACTS).clear();
    lock(&ASKED).clear();
    lock(&CONSENTED).clear();
    lock(&DECISIONS).clear();
    *lock(&DB_WRITES_APPROVED) = false;
}

pub fn asked(input: &Value) -> Option<Asked> {
    lock(&ASKED).get(&key(input)).cloned()
}

pub(super) fn approved_dirs(input: &Value) -> Vec<PathBuf> {
    lock(&ASKED).get(&key(input)).map(|asked| asked.dirs.clone()).unwrap_or_default()
}

pub(super) fn markers(input: &Value) -> Value {
    lock(&ASKED).get(&key(input)).map(|asked| asked.markers.clone()).unwrap_or_default()
}

pub fn taken(input: &Value, depth: usize) {
    let input_key = key(input);
    let asked = lock(&ASKED).remove(&input_key);
    lock(&FACTS).remove(&input_key);
    if asked.as_ref().is_some_and(|asked| asked.db_writes) && depth == 0 {
        *lock(&DB_WRITES_APPROVED) = true;
    }
    if let Some(slug) = asked.and_then(|asked| asked.pending).filter(|_| depth == 0) {
        lock(&CONSENTED).insert(slug);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ruling {
    Public,
    Unknown,
    SomeoneElse,
}

impl Ruling {
    fn remembered(self) -> bool {
        self != Ruling::Unknown
    }

    fn question(self, title: &str) -> String {
        let named = if title.is_empty() { None } else { Some(format!("\"{title}\"")) };
        let subject = named.clone().unwrap_or_else(|| "This artifact".into());
        let object = named.unwrap_or_else(|| "this artifact".into());
        let question = match self {
            Ruling::Public => format!("{subject} is public. Allow Claude to change it?"),
            Ruling::SomeoneElse => format!("{subject} was made by someone else. Allow Claude to change it?"),
            Ruling::Unknown => format!("Claude couldn't check who can see {object}. Allow Claude to change it?"),
        };
        if self.remembered() {
            format!("{} for the rest of this conversation?", question.strip_suffix('?').unwrap_or(&question))
        } else {
            question
        }
    }
}

fn write_ruling(share: Option<&Share>) -> Option<Ruling> {
    let Some(share) = share.filter(|share| !share.probe_failed) else {
        return Some(Ruling::Unknown);
    };
    match share.mode.as_str() {
        "unknown" => Some(Ruling::Unknown),
        "public" => Some(Ruling::Public),
        _ if share.external => Some(Ruling::SomeoneElse),
        _ => None,
    }
}

const NOTHING_TO_REMOVE: &str = "A `null` entry in `files` removes a file from an existing artifact, and this publish would create a new artifact, which has nothing to remove. Drop the `null` entries, or, to update an existing artifact, pass its `url`.";

pub(crate) fn file_guard(rt: &super::Runtime, name: &str, input: &Value) -> Option<super::ToolOutput> {
    if name != super::artifact::NAME || action(input) != "publish" { return None; }
    let files = input.get("files")?;
    let cwd = rt.cwd();
    if let Err(error) = super::artifact_frame::support::check_paths(input, &cwd, &rt.additional_dirs) {
        return Some(super::ToolOutput::err(error));
    }
    if files.as_object().is_some_and(|map| map.values().any(Value::is_null))
        && input.get("url").is_none() && publish_target(&cwd, input).is_none()
    {
        return Some(super::ToolOutput::err(NOTHING_TO_REMOVE));
    }
    None
}

fn supporting_files(input: &Value) -> (usize, usize) {
    match &input["files"] {
        Value::Array(files) => (files.len(), 0),
        Value::Object(files) => {
            let removals = files.values().filter(|v| v.is_null()).count();
            (files.len() - removals, removals)
        }
        _ => (0, 0),
    }
}

fn supporting_notice(uploads: usize, removals: usize, update: bool) -> String {
    let mut text = String::new();
    let plural = |n| if n == 1 { "" } else { "s" };
    if uploads > 0 {
        text.push_str(&format!(" Also uploads {uploads} supporting file{}.", plural(uploads)));
    }
    if removals > 0 {
        text.push_str(&format!(" Also removes {removals} file{} from its current version.", plural(removals)));
    }
    if update && uploads + removals > 0 {
        text.push_str(" The other published files stay.");
    }
    text
}

pub fn check(view: &View, input: &Value) -> Option<Check> {
    match action(input) {
        "publish" => {}
        "comments" => return Some(Check::Allow("other")),
        "reply" => return Some(reply_check(input)),
        "resolve" => return Some(resolve_check(view)),
        "read_db" => return read_db_check(view, input),
        "write_db" => return Some(write_db_check(view, input)),
        "delete" => return Some(settled(input, delete_check(view, input))),
        "list_files" | "read_file" => return Some(settled(input, files_check(view, input))),
        "resume_replies" => return Some(resume_check(view, input)),
        _ => return None,
    }
    if let Some(type_url) = input.get("type_url").and_then(Value::as_str) {
        if !super::artifact_def::GATES.type_create {
            return Some(Check::Deny(refusal(TYPE_URL_UNAVAILABLE.into(), "other", "Artifact types are not enabled in this session")));
        }
        let Some(slug) = slug_of(type_url) else {
            return Some(Check::Deny(refusal(TYPE_URL_BAD.into(), "safetyCheck", "Unparseable Artifact type URL")));
        };
        if input.get("file_path").is_none_or(Value::is_null) {
            return Some(type_create_check(view, input, &slug));
        }
    }
    let Some(file_path) = input.get("file_path").and_then(Value::as_str) else {
        return Some(Check::Deny(refusal("file_path is required to publish".into(), "other", "Publish input missing required fields")));
    };
    let path = resolve(view.cwd, file_path);
    let markdown = extension(&path) == ".md";
    let facts = lock(&FACTS).get(&key(input)).cloned().unwrap_or_default();
    let outside = view.outside;
    let edits = input.get("edits").and_then(Value::as_array).map_or(0, Vec::len);
    let edits_ask = edits > 0 && view.edits_ask;
    let plan = view.mode == Mode::Plan;
    let earlier = published_at(&path);
    let url = input.get("url").and_then(Value::as_str);
    let target_url = url.map(str::to_string).or_else(|| earlier.as_ref().map(|(_, url, _)| url.clone()));
    let target = target_url.as_deref().and_then(slug_of);
    let (uploads, removals) = supporting_files(input);
    if removals > 0 && target_url.is_none() {
        return Some(Check::Deny(refusal(NOTHING_TO_REMOVE.into(), "other", NOTHING_TO_REMOVE)));
    }
    let probed = target.as_deref().and_then(share);
    let declares = ["capabilities", "contract"].iter().any(|field| input.get(*field).is_some_and(|value| !value.is_null()));
    let live_or_unknown = probed.as_ref().is_some_and(|share| share.shared_live || share.probe_failed);
    let notice = publish_notice(input, target.as_deref());

    if notice.is_none() && !outside && !edits_ask && !facts.redirected && url.is_none() && !declares && earlier.is_some() && target.is_some() && !live_or_unknown && !plan {
        return Some(Check::Allow("other"));
    }

    let unreadable = !outside && facts.unreadable;
    let tag = if outside { None } else { facts.title.clone() };
    let param = if markdown { None } else { input.get("title").and_then(Value::as_str).and_then(clean) };
    let kept = match (&earlier, &target) {
        (Some((slug, _, title)), Some(target)) if slug == target && !title.is_empty() => Some(title.clone()),
        _ => None,
    };
    let name = if (outside || unreadable) && !markdown && param.is_some() { None } else { tag.or(param).or(kept) };
    let page = name.as_deref().map(knt).filter(|name| !name.is_empty());

    let private = target_url.is_none()
        || probed.as_ref().is_some_and(|share| !share.probe_failed && !share.shared_live && share.mode == "owner");
    let reach = match &probed {
        Some(share) if share.probe_failed => " Its share status couldn't be confirmed.".to_string(),
        Some(share) if share.shared_live => format!(" It's shared with {}, and viewers see updates immediately.", audience(share)),
        Some(share) if share.mode != "owner" => format!(" It's shared with {}, and viewers see a pinned earlier version.", audience(share)),
        _ if private => " It stays private to you until you share it.".to_string(),
        _ => String::new(),
    };
    let mut trailer = Vec::new();
    let retarget = match url {
        None => String::new(),
        Some(url) => match slug_of(url) {
            None => ", replacing an existing page (unrecognized address)".to_string(),
            Some(slug) => {
                trailer.push(format!("replacing: {}", artifact_url(&slug)));
                let current = share(&slug).and_then(|share| share.title).map(|title| yg(&title)).filter(|title| !title.is_empty());
                match current {
                    None => ", replacing an existing page".to_string(),
                    Some(current) if name.as_deref().is_some_and(|name| yg(name) == current) => ", replacing its current page".to_string(),
                    Some(current) => format!(", replacing the page \"{current}\""),
                }
            }
        },
    };
    let (shown, in_scratch) = shown_path(file_path, view.cwd);
    let printed = kie(&wk(&np(&shown).unwrap_or_else(|| "(unprintable path)".into())));
    let scratch = if in_scratch { format!(" {SCRATCH_NOTE}") } else { String::new() };
    let subject = if facts.redirected {
        format!("\"{printed}\"{scratch} (a symlink or changing file whose target couldn't be verified)")
    } else {
        format!("\"{printed}\"{scratch}")
    };
    let host = match &page {
        Some(page) => format!("to host as the page \"{page}\""),
        None => "to host as a page".to_string(),
    };
    let edited = if edits > 0 { format!(" Also makes {edits} {} to that file on disk.", if edits == 1 { "edit" } else { "edits" }) } else { String::new() };
    let tail = if trailer.is_empty() { String::new() } else { format!("\n\n{}", trailer.join("\n")) };
    let noticed = notice.as_deref().map(|notice| format!("\n\n{notice}")).unwrap_or_default();
    let files = supporting_notice(uploads, removals, target_url.is_some());
    let message = format!("Claude wants to publish {subject}, uploading it to claude.ai (Anthropic's servers) {host}{retarget}.{noticed}{reach}{edited}{files}{tail}");

    if plan && !view.can_prompt {
        return Some(Check::Deny(refusal(PLAN_REFUSAL.into(), "safetyCheck", PLAN_REFUSAL_REASON)));
    }
    if notice.is_some() {
        if let Some(denial) = create_refusal(view, &facts.turn, target.is_none()) {
            return Some(Check::Deny(denial));
        }
    }

    let stale = target.clone().filter(|slug| {
        edits == 0
            && !outside
            && !facts.redirected
            && !facts.unverified
            && !declares
            && !plan
            && input.get("force") != Some(&Value::Bool(true))
            && viewed_version(slug).is_none()
    });
    let guard = |check: Check| stale_guard(view, stale.as_deref(), check);

    let widened = outside || edits_ask || facts.redirected || declares || (target_url.is_some() && target.is_none());
    if notice.is_none() && !widened && !plan && facts.turn.human() {
        let Some(slug) = target.clone() else {
            return Some(guard(Check::Allow("")));
        };
        let Some(ruling) = write_ruling(probed.as_ref()) else {
            return Some(guard(Check::Allow("")));
        };
        if ruling.remembered() && lock(&CONSENTED).contains(&slug) {
            return Some(guard(Check::Allow("")));
        }
        let title = display_title(&slug, earlier.as_ref());
        let question = ruling.question(&title);
        let link = artifact_url(&slug);
        let mut lines = Vec::new();
        let linked = ruling == Ruling::SomeoneElse;
        if !question.contains(&link) && (linked || title.is_empty()) {
            lines.push(link);
        }
        let note = audience_note(probed.as_ref());
        let values = if note.is_empty() || ruling == Ruling::Public { Vec::new() } else { vec![note] };
        let asked = Asked {
            card: Some(Card { question: question.clone(), lines, values }),
            always_allow: false,
            pending: ruling.remembered().then_some(slug),
            ..Asked::default()
        };
        capped(&mut lock(&ASKED), key(input), asked);
        return Some(guard(Check::Ask(Ask { message: question.clone(), reason_type: "safetyCheck", reason: question, approvable: true })));
    }

    let auto = view.mode == Mode::Auto;
    let (reason_type, reason, approvable) = if notice.is_some() {
        ("safetyCheck", message.clone(), false)
    } else if plan {
        ("safetyCheck", PLAN_REASON.to_string(), false)
    } else if facts.redirected {
        let shown = if auto { "only the full consent dialog shows" } else { "the full consent dialog shows" };
        ("safetyCheck", format!("The publish source does not verifiably match its spelling \u{2014} approval must see that, which {shown}"), !auto)
    } else if outside || edits_ask {
        ("safetyCheck", message.clone(), true)
    } else {
        ("other", message.clone(), true)
    };
    let card = publish_card(&reason, target.as_deref(), earlier.as_ref());
    let offered = notice.is_none() && approvable && !edits_ask;
    let not_own = facts.turn.subagent || facts.foreign;
    let asked = Asked {
        card,
        always_allow: offered && !not_own,
        vetoed: offered && not_own,
        default_no: notice.is_some(),
        markers: if notice.is_some() { serde_json::json!({USER_ONLY_ASK: true}) } else { Value::Null },
        ..Asked::default()
    };
    capped(&mut lock(&ASKED), key(input), asked);
    Some(guard(Check::Ask(Ask { message, reason_type, reason, approvable })))
}

fn plain_ask(input: &Value, message: String, reason_type: &'static str, reason: String, approvable: bool, dirs: Vec<PathBuf>, db_writes: bool) -> Check {
    let asked = Asked { dirs, db_writes, ..Asked::default() };
    capped(&mut lock(&ASKED), key(input), asked);
    Check::Ask(Ask { message, reason_type, reason, approvable })
}

fn reply_audience(slug: Option<&str>) -> &'static str {
    match slug.and_then(share) {
        Some(share) if !share.probe_failed && share.mode == "owner" => "viewers of this artifact (not currently shared)",
        Some(share) if !share.probe_failed => match audience(&share) {
            "your organization" => "your organization (the artifact is shared)",
            "specific users" => "specific users (the artifact is shared)",
            "anyone with the link" => "anyone with the link (the artifact is shared)",
            "specific users in another organization" => "specific users in another organization (the artifact is shared)",
            "everyone with access to the agent that created it" => "everyone with access to the agent that created it (the artifact is shared)",
            _ => "others (unrecognized share mode \u{2014} treating as shared) (the artifact is shared)",
        },
        _ => "viewers of this artifact (share status could not be confirmed)",
    }
}

fn lower_uuid(text: &str) -> bool {
    static RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap());
    RE.is_match(text)
}

fn reply_check(input: &Value) -> Check {
    let slug = input.get("url").and_then(Value::as_str).and_then(slug_of);
    let tid = input.get("thread_id").and_then(Value::as_str).filter(|id| lower_uuid(id)).unwrap_or("(invalid)");
    let audience = reply_audience(slug.as_deref());
    let text = input.get("text").and_then(Value::as_str).unwrap_or_default();
    let target = slug.as_deref().map_or_else(|| "an artifact (unrecognized address)".to_string(), artifact_url);
    let message = format!("Claude wants to reply to comment thread {tid} on {target} \u{2014} visible to {audience}: \"{text}\"");
    let reason = format!("Posting a reply to comment thread {tid}, visible to {audience}, requires confirmation");
    plain_ask(input, message, "other", reason, true, Vec::new(), false)
}

fn resolve_check(view: &View) -> Check {
    if view.mode == Mode::Plan {
        return Check::Deny(refusal(
            "Resolving a comment thread is a write visible to artifact viewers, and plan mode only plans \u{2014} note the intended resolve in the plan and run it when executing.".into(),
            "safetyCheck",
            "Plan mode never mutates comment-thread state",
        ));
    }
    Check::Allow("other")
}

fn resume_check(view: &View, input: &Value) -> Check {
    let deny = |message: &str, reason: &str| Check::Deny(refusal(message.into(), "other", reason));
    if crate::env_registry::js_truthy("CLAUDE_CODE_REMOTE") {
        return deny(
            "Resuming auto-replies is a live-session action; in a remote session comment wakes ride durable watch subscriptions \u{2014} use action \"watch\" to re-register one. Nothing here needs approval.",
            "Remote sessions have no live-rail stop latch \u{2014} a resume is structurally a no-op there",
        );
    }
    if super::artifact_autoreact::disarmed() {
        return deny(
            "Auto-replies are disarmed for this whole session (the kill-all-agents gesture) and a resume cannot reverse that \u{2014} a new session re-arms on publish. Nothing here needs approval; do not retry in this session.",
            "The session-wide auto-reply disarm is terminal \u{2014} a resume is structurally a no-op",
        );
    }
    if !super::artifact_autoreact::enabled() {
        return deny(
            "This session has not opted into automatic comment replies, so there is nothing a resume could re-enable. Nothing here needs approval; do not retry in this session.",
            "The auto-react opt-in is session-terminal and off \u{2014} a resume is structurally a no-op",
        );
    }
    let facts = lock(&FACTS).get(&key(input)).cloned().unwrap_or_default();
    let context = if facts.turn.subagent { "subagent" } else { super::artifact_watch::session_runtime().map_or("print", |rt| super::artifact_frame::publish_context(&rt)) };
    if !super::artifact_watch::holds_watches(context) {
        return deny(
            "Resuming auto-replies needs the session that holds the live watch; this session type cannot hold one. Nothing here needs approval; the user can resume from their interactive session.",
            "This session shape cannot hold the live socket a resume re-arms \u{2014} structurally a no-op",
        );
    }
    let slug = input.get("url").and_then(Value::as_str).and_then(slug_of);
    let held = slug.as_deref().and_then(super::artifact_autoreact::resume_kind);
    let (Some(slug), Some(held)) = (slug.clone(), held) else {
        if slug.is_some_and(|slug| super::artifact_watch::is_stopped(&slug)) {
            return deny(
                "Automatic replies are off for this artifact because watching it was stopped earlier in this session \u{2014} there is no separate auto-reply stop to resume. If the user wants them back, call the watch action for this artifact (which may ask before re-arming the watch); replies return with the next publish after that. Nothing here needs approval.",
                "The replies are held by the artifact's watch stop, which only an approved re-watch clears \u{2014} a resume is a no-op",
            );
        }
        return deny(
            "No auto-reply stop or pause is recorded for this artifact in this session, so there is nothing to resume (an interrupt's pause lifts on its own when the user sends a message). Nothing here needs approval.",
            "No auto-reply stop is recorded for this artifact \u{2014} a resume is a no-op",
        );
    };
    if !facts.turn.human() {
        return Check::Deny(refusal(
            format!("Auto-replies were NOT resumed: {RESUME_UNVERIFIED_TURN}, so there is no consent to reverse the stop. Raise it with the user; if they do want auto-replies back, their own next message can ask for it. Do not retry it in this turn, and do not reply to the comments yourself in this turn either \u{2014} list them for the user."),
            "safetyCheck",
            "Resuming auto-replies reverses a stop \u{2014} only a request made in a turn the user started may ask for it",
        ));
    }
    let plan = view.mode == Mode::Plan;
    if plan && !view.can_prompt {
        return Check::Deny(refusal(
            "Resuming auto-replies from plan mode needs a consent surface, and no one can answer the prompt in this session. Raise the resume with the user in chat; do not retry it in this session.".into(),
            "safetyCheck",
            "Reversing a user stop from plan mode requires a live human consent surface",
        ));
    }
    super::artifact_autoreact::note_resume_sight(key(input), &slug);
    let watch_stopped = super::artifact_watch::is_stopped(&slug);
    if let Some(denial) = unreachable_refusal(&slug, "Auto-replies were not resumed") {
        return Check::Deny(denial);
    }
    if held == "yielded" && !watch_stopped && !plan {
        return Check::Allow("other");
    }
    let what = match held {
        "yielded" => " that another session of this conversation took over",
        "swept" => " that were paused when the user interrupted the session (Ctrl+C or Stop)",
        _ => " that were stopped earlier this session",
    };
    let approving = match held {
        "yielded" => "approving takes unattended public replies back from the other session of this conversation that holds them",
        "swept" => "approving resumes unattended public replies, including to comments sent to Claude since the interrupt",
        _ => "approving re-arms unattended public replies",
    };
    let rearms = if watch_stopped { ", and re-arms the live watch of this artifact (stopped earlier this session)" } else { "" };
    let lead = "Claude reports that you asked it to resume automatic comment replies on this artifact";
    let message = match held {
        "killed" => format!("{lead} \u{2014} they were stopped earlier in this session. Resuming re-arms the live watch and lets Claude post public replies to new to-Claude comments unattended, for the rest of this session. Deny this if you did not ask for it"),
        "yielded" => format!("{lead} \u{2014} they were handed to another session of this conversation (it resumed the conversation, or you published there). Resuming takes them back here (that session is asked to pause) and lets Claude post unattended public replies to comments sent to Claude for the rest of this session. Deny this if you did not ask for it"),
        _ => format!("{lead} \u{2014} they were paused earlier in this session, when you interrupted it (Ctrl+C or Stop). Resuming lets Claude post unattended public replies again (reconnecting the live watch if it dropped) to comments sent to Claude \u{2014} including any sent since the interrupt \u{2014} for the rest of this session. Deny this if you did not ask for it"),
    };
    let reported = "Claude reports the user asked to resume automatic comment replies";
    let reason = if plan {
        format!("{reported}{what} \u{2014} {approving}{rearms}; in plan mode the approval must come from the user, not the auto-permission classifier. Deny if the user did not ask")
    } else {
        format!("{reported}{what} \u{2014} {approving} for the rest of the session{rearms}.\nDeny if the user did not ask")
    };
    capped(&mut lock(&ASKED), key(input), Asked { always_allow: false, ..Asked::default() });
    Check::Ask(Ask { message, reason_type: "safetyCheck", reason, approvable: !plan })
}

const RESUME_UNVERIFIED_TURN: &str = "this request did not come in a turn this session can verify the user started (a task notification, a wakeup, or a stop receipt started it \u{2014} or a typed /command, whose origin is not recorded)";

fn read_db_check(view: &View, input: &Value) -> Option<Check> {
    let out_dir = input.get("out_dir").and_then(Value::as_str)?;
    let slug = input.get("url").and_then(Value::as_str).and_then(slug_of)?;
    let base = if out_dir.is_empty() { view.cwd.to_path_buf() } else { resolve(view.cwd, out_dir) };
    let dir = match input.get("collection").and_then(Value::as_str) {
        Some(collection) => collection.split('/').fold(base, |dir, part| dir.join(part.replace('~', "@"))),
        None => base,
    };
    if !(view.write_asks)(&dir.join("document.json")) {
        return None;
    }
    let shown = dir.join("*.json").to_string_lossy().into_owned();
    let message = format!("Claude wants to save documents from the database of {} as JSON files at {shown}", artifact_url(&slug));
    let reason = format!("Claude wants to save artifact database documents as {shown}");
    Some(plain_ask(input, message, "other", reason, true, vec![dir], false))
}

fn write_db_check(view: &View, input: &Value) -> Check {
    let plan = view.mode == Mode::Plan;
    if plan && !view.can_prompt {
        return Check::Deny(refusal(
            "Database writes from plan mode need a consent surface, and no one can answer the prompt in this session. Keep planning in the plan file and raise the write with the user in chat; do not retry this write in this session.".into(),
            "safetyCheck",
            "Plan-mode artifact database writes require a live human consent surface",
        ));
    }
    let file = input.get("file_path").and_then(Value::as_str);
    let remembers = file.is_none();
    if remembers && !plan && *lock(&DB_WRITES_APPROVED) {
        return Check::Allow("other");
    }
    let slug = input.get("url").and_then(Value::as_str).and_then(slug_of);
    let owner = match slug.as_deref().and_then(share) {
        None => String::new(),
        Some(share) if share.probe_failed || share.role.as_deref().is_none_or(|role| role == "unknown") => " Couldn't confirm whether this artifact is yours.".into(),
        Some(share) if share.role.as_deref() == Some("owner") => String::new(),
        Some(_) => " This artifact belongs to someone else \u{2014} approving will write into their database.".into(),
    };
    let from = file.map(|file| format!(" from the local file \"{}\"", shown_path(file, view.cwd).0)).unwrap_or_default();
    let covers = if remembers {
        "; approving covers database writes this session to artifacts that aren't public or known to reach people outside your organization."
    } else {
        "; each such write asks again."
    };
    let message = format!("Claude wants to write to this artifact's database{from} \u{2014} writes persist and are visible to everyone who can open the artifact{covers}{owner}");
    let reason = format!(
        "Claude wants to edit this artifact's data.{owner}{}",
        if remembers { " Approving covers data edits this session to artifacts that aren't public or known to reach people outside your organization." } else { "" }
    );
    let (reason_type, approvable) = if plan { ("safetyCheck", false) } else { ("other", true) };
    plain_ask(input, message, reason_type, reason, approvable, Vec::new(), remembers)
}

fn settled(input: &Value, check: Check) -> Check {
    if !matches!(check, Check::Ask(_)) {
        lock(&ASKED).remove(&key(input));
    }
    check
}

fn unanswerable(view: &View) -> bool {
    view.mode == Mode::BypassPermissions || !view.can_prompt
}

fn others_wrote(share: &Share) -> bool {
    share.writers.cowritten || share.writers.authored_by_others || share.writers.outside_writer == Some(true)
}

fn unreachable_refusal(slug: &str, nothing: &str) -> Option<Denial> {
    let probed = share(slug).filter(|share| share.probe_failed)?;
    match probed.probe_error.as_deref() {
        Some("boot_403_restricted_sandbox") => Some(refusal(format!("{nothing}. {SANDBOX_REFUSED}."), "other", "Artifacts refuse this sign-in from this session's sandbox")),
        Some("boot_org_mismatch") => Some(refusal(
            format!("{}: {OTHER_ORGANIZATION}. {nothing}; tell the user.", artifact_url(slug)),
            "other",
            "Artifact is in another of the user's organizations, or one they are no longer part of",
        )),
        _ => None,
    }
}

fn delete_it_yourself() -> &'static str {
    if super::artifact_def::cowork_host() {
        "the user can delete it themselves on claude.ai, from the Artifact's own menu."
    } else {
        "the user can delete it themselves: in the Claude Code terminal `/artifacts` lists their Artifacts (press d to delete the selected one), or on claude.ai from the Artifact's own menu."
    }
}

fn delete_check(view: &View, input: &Value) -> Check {
    let surface = || {
        if view.mode == Mode::Plan {
            return Some(refusal(
                "Artifacts cannot be deleted from plan mode. Finish planning first; do not retry this delete while in plan mode.".into(),
                "safetyCheck",
                "Plan mode does not delete Artifacts",
            ));
        }
        (view.mode == Mode::DontAsk || unanswerable(view)).then(|| {
            refusal(
                format!("Deleting an Artifact needs the user's confirmation, and no one can answer it in this session, so nothing was deleted. Do not retry the delete in this session; {}", delete_it_yourself()),
                "safetyCheck",
                "Artifact deletes require a live human confirmation surface",
            )
        })
    };
    if let Some(denial) = surface() {
        return Check::Deny(denial);
    }
    let slug = input.get("url").and_then(Value::as_str).and_then(slug_of);
    if slug.is_some() && super::artifact_def::cloud_session() {
        let message = if super::artifact_def::cowork_host() {
            format!("Deleting Artifacts isn't available in this cloud session right now, so nothing was deleted; do not retry here. If the Artifact is the user's own, {}", "the user can delete it themselves on claude.ai, from the Artifact's own menu.")
        } else {
            "Deleting Artifacts isn't available in this cloud session right now, so nothing was deleted; do not retry here. If the Artifact is the user's own, they can delete it themselves on claude.ai from the Artifact's own menu, or with `/artifacts` in Claude Code on their own machine (press d on the selected one).".to_string()
        };
        return Check::Deny(refusal(message, "safetyCheck", "This cloud session cannot delete Artifacts right now"));
    }
    let Some(slug) = slug else {
        return Check::Deny(refusal(
            "This is not an Artifact url Claude can delete. Use the Artifact's claude.ai link from the publish result or action \"list\".".into(),
            "safetyCheck",
            "Unparseable Artifact url \u{2014} the delete cannot be addressed or probed for ownership",
        ));
    };
    if let Some(denial) = unreachable_refusal(&slug, "Nothing was deleted") {
        return Check::Deny(denial);
    }
    let probed = share(&slug);
    let url = artifact_url(&slug);
    let owned = probed.as_ref().is_some_and(|share| !share.probe_failed && share.role.as_deref() == Some("owner"));
    if !owned {
        let someone_else = probed.as_ref().is_some_and(|share| {
            !share.probe_failed && (share.role.as_deref().is_some_and(|role| role != "unknown" && role != "owner") || share.mode == "public")
        });
        let missing = probed.as_ref().is_some_and(|share| share.probe_failed && share.probe_error.as_deref() == Some("boot_404"));
        let (message, reason) = if someone_else {
            (format!("The Artifact at {url} belongs to someone else, and only its owner can delete it. Nothing was deleted; tell the user."), "Only an Artifact's owner can delete it")
        } else if missing {
            (format!("There is no Artifact at {url} \u{2014} it may already be deleted, the link is wrong, or it isn't one the user can see. Nothing to delete; tell the user."), "No Artifact at that url that the user can see")
        } else {
            (format!("Couldn't confirm that the Artifact at {url} is the user's own, so nothing was deleted. Retry once; if it still fails, {}", delete_it_yourself()), "Artifact ownership could not be confirmed before a delete")
        };
        return Check::Deny(refusal(message, "safetyCheck", reason));
    }
    let title = display_title(&slug, super::artifact_frame::published_page(&slug).as_ref());
    let question = if title.is_empty() { format!("Permanently delete {url}?") } else { format!("Permanently delete \"{title}\"?") };
    let marked = !title.is_empty() && probed.as_ref().is_some_and(others_wrote);
    let message = if marked { format!("{AUTHORED_BY_OTHERS}{question}") } else { question.clone() };
    let asked = Asked {
        card: Some(Card { question: question.clone(), lines: Vec::new(), values: Vec::new() }),
        default_no: true,
        markers: serde_json::json!({DELETE_PIN: {"slug": slug}}),
        ..Asked::default()
    };
    capped(&mut lock(&ASKED), key(input), asked);
    Check::Ask(Ask { message, reason_type: "safetyCheck", reason: question, approvable: false })
}

fn saves(cwd: &Path, input: &Value) -> Option<(Vec<String>, PathBuf)> {
    let paths: Vec<String> = match (input.get("path").and_then(Value::as_str), input.get("paths").and_then(Value::as_array)) {
        (Some(path), None) => vec![path.to_string()],
        (None, Some(paths)) => paths.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        _ => return None,
    };
    if paths.is_empty() {
        return None;
    }
    match input.get("out_dir").and_then(Value::as_str).filter(|dir| !dir.is_empty()) {
        Some(dir) => Some((paths, resolve(cwd, dir))),
        None => match crate::scratchpad::current() {
            Some(scratch) => Some((paths, scratch)),
            None => Some((paths, cwd.to_path_buf())),
        },
    }
}

fn printed(text: &str) -> String {
    np(text).unwrap_or_else(|| "(unprintable path)".into())
}

fn files_check(view: &View, input: &Value) -> Check {
    let read_file = action(input) == "read_file";
    let Some(slug) = input.get("url").and_then(Value::as_str).and_then(slug_of) else {
        return Check::Deny(refusal(
            "This is not an artifact url Claude can read files from. Use the artifact url from the list or publish result.".into(),
            "safetyCheck",
            "Unparseable artifact url \u{2014} ownership cannot be probed for the file read",
        ));
    };
    let saved = if read_file {
        match saves(view.cwd, input) {
            Some(saved) => Some(saved),
            // The call's own validation answers an input naming no path.
            None => return Check::Allow("other"),
        }
    } else {
        None
    };
    if let Some((paths, base)) = &saved {
        if paths.iter().any(|path| crate::bash_guards::worktree::paths::network_share(&base.join(path).to_string_lossy())) {
            return Check::Deny(refusal(
                format!("{} saves only to local directories \u{2014} out_dir names a network path or cannot be resolved", action(input)),
                "other",
                "Artifact reads write only local, non-network paths",
            ));
        }
    }
    if let Some(denial) = unreachable_refusal(&slug, "Nothing was read or changed") {
        return Check::Deny(denial);
    }
    let scratch = crate::scratchpad::current();
    let outside = saved.as_ref().is_some_and(|(paths, base)| {
        paths.iter().any(|path| !crate::scratchpad::contains(view.cwd, &base.join(path).to_string_lossy()))
    });
    let probed = share(&slug);
    let known = probed.as_ref().filter(|share| !share.probe_failed);
    let owned = known.is_some_and(|share| share.role.as_deref() == Some("owner"));
    let cowritten = owned && known.is_some_and(|share| share.writers.cowritten);
    let own = owned && !cowritten;
    let ownership_unknown = match known {
        None => true,
        Some(share) => match share.role.as_deref() {
            Some("unknown") => true,
            Some(_) => false,
            None => share.mode != "public",
        },
    };
    let plan = view.mode == Mode::Plan;
    let nobody = unanswerable(view);
    let cowork = super::artifact_def::cowork_host();
    let lone = (plan || cowork) && nobody;
    let title = display_title(&slug, super::artifact_frame::published_page(&slug).as_ref());
    let named = if title.is_empty() { "this artifact".to_string() } else { format!("\"{title}\"") };
    let url = artifact_url(&slug);
    let marked = !title.is_empty() && probed.as_ref().is_none_or(|share| !owned || others_wrote(share));
    let mark = if marked { AUTHORED_BY_OTHERS } else { "" };

    if outside && (lone || (view.mode != Mode::BypassPermissions && !view.can_prompt && view.mode != Mode::Auto)) {
        let (why, instead) = if scratch.is_none() {
            ("this session has no scratchpad directory, so every read_file save needs the user\u{2019}s approval", "this file cannot be saved here; other files can still be read, or the user can run this read where they can approve it.")
        } else {
            ("read_file saves outside the session scratchpad only with the user\u{2019}s approval", "omit out_dir so the file lands under the scratchpad, where it can be read back.")
        };
        return Check::Deny(refusal(
            format!("{why}, and no one can answer the prompt in this session \u{2014} {instead}"),
            "safetyCheck",
            "A published file saved outside the session scratchpad carve-out requires a live human consent surface in this session",
        ));
    }
    if !own && lone {
        let whose = if cowritten {
            "the files of this artifact, which a co-writer has also published to,".to_string()
        } else if known.is_some() && !ownership_unknown {
            "someone else's artifact files".to_string()
        } else {
            "the files of an artifact whose ownership couldn't be confirmed".to_string()
        };
        return Check::Deny(refusal(
            format!("Reading or listing {whose} needs a consent surface, and no one can answer the prompt in this session \u{2014} raise the read with the user in chat; do not retry it in this session."),
            "safetyCheck",
            &format!("First reads of {whose} require a live human consent surface in this session"),
        ));
    }
    let about = |kind: &str| match kind {
        "unknown" => format!("Claude couldn't check who made {named}."),
        "cowritten" => format!("Other people can edit {named}."),
        _ if title.is_empty() => "This artifact was made by someone else.".to_string(),
        _ => format!("\"{title}\" was made by someone else."),
    };
    let save_asks = outside && saved.as_ref().is_some_and(|(paths, base)| paths.iter().any(|path| (view.write_asks)(&base.join(path))));
    if !save_asks {
        if !ownership_unknown {
            return Check::Allow(if own { "other" } else { "" });
        }
        // `MY` with the `foreign_read` ruling, answered by the classifier
        // for this call.
        let question = format!("{} Let Claude read it?", about("unknown"));
        if nobody {
            return Check::Deny(refusal(format!("{mark}Nothing was done. This needs a yes to: {question} No one can answer in this session."), "safetyCheck", "Artifact foreign_read ask has no one to answer it"));
        }
        let lines = if question.contains(&url) { Vec::new() } else { vec![url] };
        let asked = Asked { card: Some(Card { question: question.clone(), lines, values: Vec::new() }), ..Asked::default() };
        capped(&mut lock(&ASKED), key(input), asked);
        return Check::Ask(Ask { message: format!("{mark}{question}"), reason_type: "safetyCheck", reason: question, approvable: true });
    }
    let (paths, base) = saved.unwrap_or_default();
    let dir = printed(&base.to_string_lossy());
    let save = |from: &str| {
        if paths.len() > 1 {
            format!("save {} files{from} to \"{dir}\"", paths.len())
        } else {
            format!("save \"{}\"{from} to \"{dir}\"", printed(paths.first().map_or("", String::as_str)))
        }
    };
    let question = if own {
        format!("Let Claude {}?", save(&format!(" from {named}")))
    } else {
        let kind = if cowritten { "cowritten" } else if ownership_unknown { "unknown" } else { "someone_else" };
        format!("{} Let Claude read it and {}?", about(kind), save(""))
    };
    let folder = if scratch.is_none() { "This session has no scratchpad, so every save asks you first." } else { "That folder is outside this session's scratchpad." };
    let covers = if own {
        String::new()
    } else {
        format!(" Approving covers its files{} for the rest of the conversation.", if super::artifact_def::GATES.copy { ", and copying them into other artifacts," } else { "" })
    };
    let reason = format!("{question} {folder}{covers}");
    let dirs = paths.iter().filter_map(|path| base.join(path).parent().map(Path::to_path_buf)).collect();
    let asked = Asked { dirs, ..Asked::default() };
    capped(&mut lock(&ASKED), key(input), asked);
    Check::Ask(Ask { message: format!("{mark}{reason}"), reason_type: "safetyCheck", reason, approvable: !plan })
}

fn type_create_check(view: &View, input: &Value, slug: &str) -> Check {
    let plan = view.mode == Mode::Plan;
    if plan && !view.can_prompt {
        return Check::Deny(refusal(TYPE_PLAN_REFUSAL.into(), "safetyCheck", "Plan-mode Artifact creation requires a live human consent surface"));
    }
    let notice = crate::policy_limits::artifact_create_notice();
    if notice.is_some() {
        let turn = lock(&FACTS).get(&key(input)).map(|facts| facts.turn.clone()).unwrap_or_default();
        if let Some(denial) = create_refusal(view, &turn, true) {
            return Check::Deny(denial);
        }
    }
    let probed = share(slug);
    let type_title = yg(&probed.as_ref().and_then(|share| share.title.clone()).unwrap_or_default());
    let titled = input.get("title").and_then(Value::as_str).map(knt).filter(|title| !title.is_empty());
    let from = format!(
        "from {}{}",
        if type_title.is_empty() { "an artifact type".to_string() } else { format!("the artifact type \"{type_title}\"") },
        titled.map(|title| format!(", titled \"{title}\"")).unwrap_or_default()
    );
    let noticed = notice.as_deref().map(|notice| format!(" {notice}")).unwrap_or_default();
    let message = format!(
        "Claude wants to create a new private artifact on claude.ai {from}.{noticed} Its page was written by that type's publisher; no local file is uploaded.\n\ntype: {}",
        artifact_url(slug)
    );
    let others = probed.as_ref().is_none_or(|share| {
        share.probe_failed
            || share.role.as_deref() != Some("owner")
            || share.writers.cowritten
            || share.writers.authored_by_others
            || share.writers.outside_writer == Some(true)
    });
    let shown = if !type_title.is_empty() && others { format!("{AUTHORED_BY_OTHERS}{message}") } else { message.clone() };
    let (reason_type, reason, approvable) = if notice.is_some() {
        ("safetyCheck", message.clone(), false)
    } else if plan {
        ("safetyCheck", "Creating an Artifact is a durable change on claude.ai \u{2014} approval must come from the user, not the auto-permission classifier".to_string(), false)
    } else {
        ("other", message.clone(), true)
    };
    let asked = Asked {
        card: publish_card(&message, None, None),
        default_no: notice.is_some(),
        markers: if notice.is_some() { serde_json::json!({USER_ONLY_ASK: true}) } else { Value::Null },
        ..Asked::default()
    };
    capped(&mut lock(&ASKED), key(input), asked);
    Check::Ask(Ask { message: shown, reason_type, reason, approvable })
}

fn stale_guard(view: &View, stale: Option<&str>, check: Check) -> Check {
    let auto = view.mode == Mode::Auto;
    let refused = match (&check, stale) {
        (Check::Ask(ask), Some(_)) if view.can_prompt && view.mode != Mode::DontAsk => {
            if ask.reason_type == "safetyCheck" { !ask.approvable || !auto } else { !auto }
        }
        _ => false,
    };
    let Some(slug) = stale.filter(|_| refused) else {
        return check;
    };
    let probed = share(slug).filter(|share| !share.probe_failed);
    let read_only = probed.as_ref().is_some_and(|share| match share.role.as_deref() {
        Some(role) => !matches!(role, "owner" | "writer" | "unknown"),
        None => share.mode == "public",
    });
    Check::Deny(refusal(unviewed_refusal(read_only), "other", STALE_REASON))
}

fn publish_card(reason: &str, target: Option<&str>, earlier: Option<&(String, String, String)>) -> Option<Card> {
    if reason.trim().is_empty() {
        return None;
    }
    let (question, rest) = match reason.find("\n\n") {
        Some(at) => (&reason[..at], &reason[at + 2..]),
        None => (reason, ""),
    };
    let trailer: Vec<String> = rest.split('\n').filter(|line| !line.is_empty()).map(str::to_string).collect();
    let ends_any = |text: &str| trailer.iter().any(|line| line.ends_with(text));
    let mut lines = Vec::new();
    let mut values = trailer.clone();
    if let Some(slug) = target {
        let probed = share(slug);
        let link = artifact_url(slug);
        let title = display_title(slug, earlier);
        let named = if title.is_empty() { link.clone() } else { format!("\"{title}\"") };
        if !question.contains(&named) && !ends_any(&named) {
            lines.push(named);
        }
        let foreign = !probed.as_ref().is_some_and(|share| !share.probe_failed && share.role.as_deref() == Some("owner"));
        if foreign && !question.contains(&link) && !lines.contains(&link) && !ends_any(&link) {
            lines.push(link);
        }
        let note = audience_note(probed.as_ref());
        static QUOTED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"]*""#).unwrap());
        if !note.is_empty() && !QUOTED.replace_all(question, "").contains(&note) {
            values.push(note);
        }
    }
    Some(Card { question: question.to_string(), lines, values })
}

fn shown_path(raw: &str, cwd: &Path) -> (String, bool) {
    if raw.is_empty() {
        return (String::new(), false);
    }
    let absolute = resolve(cwd, raw);
    if let Some(root) = scratch_pairs().into_iter().find(|root| absolute.starts_with(root) && &absolute != root) {
        let relative = absolute.strip_prefix(&root).unwrap_or(&absolute);
        let parts: Vec<String> = relative.components().map(|part| part.as_os_str().to_string_lossy().into_owned()).collect();
        return (parts.join("/"), true);
    }
    let spelled = absolute.to_string_lossy().into_owned();
    let shown = home_relative(&absolute, cwd);
    let dotted = raw.split(['/', '\\']).any(|part| part == ".." || part == ".");
    let shown = if shown != spelled { shown } else if dotted { spelled } else { raw.to_string() };
    (shown, false)
}

fn home_relative(path: &Path, cwd: &Path) -> String {
    if let Ok(relative) = path.strip_prefix(cwd) {
        let relative = relative.to_string_lossy();
        if !relative.is_empty() {
            return relative.into_owned();
        }
    }
    let spelled = path.to_string_lossy().into_owned();
    if let Some(home) = crate::platform::home_dir() {
        let home = home.to_string_lossy().into_owned();
        if let Some(rest) = spelled.strip_prefix(&format!("{home}/")) {
            return format!("~/{rest}");
        }
    }
    spelled
}

static SPACES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

fn invisible(cp: u32) -> bool {
    cp <= 31
        || (127..=159).contains(&cp)
        || cp == 173
        || cp == 1564
        || (8203..=8207).contains(&cp)
        || cp == 8232
        || cp == 8233
        || (8234..=8238).contains(&cp)
        || (8288..=8297).contains(&cp)
        || (65024..=65039).contains(&cp)
        || cp == 65279
        || (65529..=65531).contains(&cp)
        || cp == 94180
        || (917504..=917999).contains(&cp)
}

fn np(text: &str) -> Option<String> {
    static IGNORABLE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[\p{Default_Ignorable_Code_Point}\x{2800}\x{1d159}\x{13441}\x{13442}\x{fffc}]").unwrap());
    static DOUBLE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"[\x{201c}\x{201d}\x{201e}\x{201f}\x{2e42}\x{ff02}\x{02f5}\x{02f6}\x{2033}\x{2034}\x{2036}\x{2037}\x{02ba}\x{02dd}\x{02ee}\x{05f4}\x{3003}\x{301d}-\x{301f}\x{275d}\x{275e}\x{2760}\x{1f676}-\x{1f678}]").unwrap()
    });
    static SINGLE_RUNS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"['\x{0060}\x{00b4}\x{02b9}\x{02bb}\x{02bc}\x{02bd}\x{02be}\x{02bf}\x{02c8}\x{02ca}\x{02cb}\x{0374}\x{0384}\x{055a}\x{05f3}\x{07f4}\x{07f5}\x{1fbd}\x{1fbf}\x{1fef}\x{1ffd}\x{1ffe}\x{2018}\x{2019}\x{201a}\x{201b}\x{2032}\x{2035}\x{275b}\x{275c}\x{275f}\x{a78b}\x{a78c}\x{ff07}\x{ff40}]{2,}").unwrap()
    });
    let spaced: String = text.chars().map(|c| if invisible(c as u32) { ' ' } else { c }).collect();
    let text = IGNORABLE.replace_all(&spaced, " ").replace('"', "'");
    let text = DOUBLE.replace_all(&text, "'");
    let text = SINGLE_RUNS.replace_all(&text, "'");
    let text = SPACES.replace_all(&text, " ");
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

static POINTER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^[\p{So}\x{002b}\x{003d}\x{005e}\x{007c}\x{007e}\x{00a2}-\x{00a5}\x{00a8}\x{00ac}\x{00af}\x{00b1}\x{00b4}\x{00b8}",
        r"\x{00d7}\x{00f7}\x{02c2}-\x{02c5}\x{02d2}-\x{02df}\x{02e5}-\x{02eb}\x{02ed}\x{02ef}-\x{02ff}\x{0375}\x{0384}\x{0385}",
        r"\x{03f6}\x{058f}\x{0606}-\x{0608}\x{060b}\x{07fe}\x{07ff}\x{0888}\x{09f2}\x{09f3}\x{09fb}\x{0af1}\x{0bf9}\x{0e3f}",
        r"\x{17db}\x{1fbd}\x{1fbf}-\x{1fc1}\x{1fcd}-\x{1fcf}\x{1fdd}-\x{1fdf}\x{1fed}-\x{1fef}\x{1ffd}\x{1ffe}\x{2044}\x{2052}",
        r"\x{207a}-\x{207c}\x{208a}-\x{208c}\x{20a0}-\x{20c1}\x{2118}\x{2140}-\x{2144}\x{214b}\x{2190}-\x{2194}\x{219a}\x{219b}",
        r"\x{21a0}\x{21a3}\x{21a6}\x{21ae}\x{21ce}\x{21cf}\x{21d2}\x{21d4}\x{21f4}-\x{22ff}\x{2320}\x{2321}\x{237c}\x{239b}",
        r"-\x{23b3}\x{23dc}-\x{23e1}\x{25b7}\x{25c1}\x{25f8}-\x{25ff}\x{266f}\x{27c0}-\x{27c4}\x{27c7}-\x{27e5}\x{27f0}-\x{27ff}",
        r"\x{2900}-\x{2982}\x{2999}-\x{29d7}\x{29dc}-\x{29fb}\x{29fe}-\x{2aff}\x{2b30}-\x{2b44}\x{2b47}-\x{2b4c}\x{309b}",
        r"\x{309c}\x{a700}-\x{a716}\x{a720}\x{a721}\x{a789}\x{a78a}\x{a838}\x{ab5b}\x{ab6a}\x{ab6b}\x{fb29}\x{fbb2}-\x{fbc2}",
        r"\x{fdfc}\x{fe62}\x{fe64}-\x{fe66}\x{fe69}\x{ff04}\x{ff0b}\x{ff1c}-\x{ff1e}\x{ff3e}\x{ff40}\x{ff5c}\x{ff5e}\x{ffe0}",
        r"-\x{ffe3}\x{ffe5}\x{ffe6}\x{ffe9}-\x{ffec}\x{10d8e}\x{10d8f}\x{11fdd}-\x{11fe0}\x{1cef0}\x{1d6c1}\x{1d6db}\x{1d6fb}",
        r"\x{1d715}\x{1d735}\x{1d74f}\x{1d76f}\x{1d789}\x{1d7a9}\x{1d7c3}\x{1e2ff}\x{1ecb0}\x{1eef0}\x{1eef1}\x{1f3fb}-\x{1f3ff}",
        r"\x{1f8d0}-\x{1f8d8}\p{Pd}\p{Pc}\p{Mn}\p{Me}\x{2212}\x{207b}\x{208b}\x{02d7}\x{2796}\x{2043}\x{30fc}\x{ff70}",
        r"\x{02c9}\x{02cd}\x{2017}\x{2053}\x{203e}\x{fe49}-\x{fe4c}\x{0640}\x{07fa}\x{1173}\x{1428}\x{180a}\x{2e0f}\x{2f00}",
        r"\x{3127}\x{3161}\x{3192}\x{31d0}\x{4e00}\x{a4ff}\x{a7f7}\x{a8fb}\x{ffda}]$",
    ))
    .unwrap()
});

fn pointer(c: char) -> bool {
    let mut buffer = [0u8; 4];
    POINTER.is_match(c.encode_utf8(&mut buffer))
}

fn wk(text: &str) -> String {
    static ARROWS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"[\x{00bb}\x{02c2}-\x{02c5}\x{02ef}-\x{02ff}\x{1405}\x{1406}\x{1409}\x{1433}\x{1434}\x{1450}\x{1451}\x{15d2}\x{2023}",
            r"\x{203a}\x{204d}\x{20d0}-\x{20ef}\x{2044}\x{2190}-\x{21ff}\x{2215}\x{226b}\x{227b}\x{227d}\x{227f}\x{2283}\x{22b1}",
            r"\x{22b3}\x{22d7}\x{22d9}\x{2571}\x{2572}\x{2303}-\x{2304}\x{232a}\x{2344}\x{2348}\x{23e9}-\x{23ef}\x{23f5}\x{25b6}",
            r"-\x{25bb}\x{261b}\x{261e}\x{276d}\x{276f}\x{2771}\x{2794}-\x{27bf}\x{27e9}\x{27eb}\x{27f0}-\x{27ff}\x{2900}-\x{297f}",
            r"\x{29a8}-\x{29af}\x{2992}\x{2994}\x{29c1}\x{29d0}\x{29f5}\x{29f8}\x{29fd}\x{2a20}\x{2a7a}\x{2aa2}\x{2aa7}\x{2aa9}",
            r"\x{2aab}\x{2aad}\x{2ab0}\x{2ab2}\x{2ab4}\x{2ab6}\x{2ab8}\x{2aba}\x{2abc}\x{2af8}\x{2b00}-\x{2bff}\x{3009}\x{300b}",
            r"\x{e000}-\x{f8ff}\x{fe65}\x{fe68}\x{ff0f}\x{ff1e}\x{ff3c}\x{ffe9}-\x{ffec}\x{1f449}\x{1f599}\x{1f59b}\x{1f59d}",
            r"\x{1f782}\x{1f800}-\x{1f8ff}\x{1faf1}\x{1fbc1}-\x{1fbc3}\x{1fbb0}-\x{1fbb8}\x{f0000}-\x{ffffd}\x{100000}-\x{10fffd}",
            r"]",
        ))
        .unwrap()
    });
    let replaced = ARROWS.replace_all(text, "?");
    let chars: Vec<char> = replaced.chars().collect();
    let mut out = String::with_capacity(replaced.len());
    let mut at = 0;
    while at < chars.len() {
        if !pointer(chars[at]) {
            out.push(chars[at]);
            at += 1;
            continue;
        }
        let mut end = at;
        while end < chars.len() && pointer(chars[end]) {
            end += 1;
        }
        if chars.get(end) == Some(&'>') {
            out.push('?');
            at = end + 1;
        } else {
            out.extend(&chars[at..end]);
            at = end;
        }
    }
    out
}

fn kie(text: &str) -> String {
    static PHRASE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)in[^\p{L}\p{N}]+this[^\p{L}\p{N}]+session[^\p{L}\p{N}]*s[^\p{L}\p{N}]+scratch[^\p{L}\p{N}]+folder").unwrap()
    });
    PHRASE.replace_all(text, "in-this-sessions-scratch-folder").into_owned()
}

fn knt(raw: &str) -> String {
    static BRACKETS: LazyLock<Regex> = LazyLock::new(|| {
        let bracket = r"[[\p{Ps}\p{Pe}\x{02f9}-\x{02fc}\x{230c}-\x{230f}\x{231c}-\x{231f}\x{239b}-\x{23cc}\x{23dc}-\x{23e1}\x{2e00}-\x{2e0d}\x{2e1c}\x{2e1d}\x{2500}-\x{257f}]--[(){}]]";
        Regex::new(&format!(r"\s*{bracket}(?:\s|{bracket})*")).unwrap()
    });
    static ANGLES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[<>\x{fe64}\x{fe65}\x{ff1c}\x{ff1e}]+").unwrap());
    static SCHEME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[:\x{fe13}\x{fe55}\x{ff1a}][/\x{ff0f}][/\x{ff0f}]").unwrap());
    let cleaned = np(&clean(raw).unwrap_or_default()).unwrap_or_default();
    let text = BRACKETS.replace_all(&cleaned, " ").replace(":\u{2215}\u{2215}", "://");
    let text = wk(&text);
    let text = ANGLES.replace_all(&text, " ");
    let text = SCHEME.replace_all(&text, ":\u{2215}\u{2215}");
    SPACES.replace_all(&text, " ").trim().to_string()
}

fn yg(raw: &str) -> String {
    let full = knt(raw);
    let mut units = 0;
    let mut cut = String::new();
    for c in full.chars() {
        units += c.len_utf16();
        if units > 80 {
            break;
        }
        cut.push(c);
    }
    if cut.len() == full.len() {
        return full;
    }
    let cut = cut.strip_suffix('\u{2215}').filter(|rest| rest.ends_with(':')).map_or(cut.clone(), str::to_string);
    format!("{cut}\u{2026}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn titles_lose_brackets_angles_and_live_schemes() {
        assert_eq!(knt("  Q3 [draft] <b>report</b>  "), "Q3 draft b report /b");
        assert_eq!(knt("see https://example.com"), "see https:\u{2215}\u{2215}example.com");
        assert_eq!(knt("say \"hi\""), "say 'hi'");
    }

    #[test]
    fn arrow_runs_ending_in_a_bracket_are_masked() {
        assert_eq!(wk("a -> b"), "a ? b");
        assert_eq!(wk("a \u{2192} b"), "a ? b");
        assert_eq!(wk("a - b"), "a - b");
    }

    #[test]
    fn long_titles_are_cut_at_eighty_units() {
        let long = "x".repeat(90);
        assert_eq!(yg(&long), format!("{}\u{2026}", "x".repeat(80)));
    }

    #[test]
    fn rulings_word_their_questions() {
        assert_eq!(Ruling::Public.question("Plan"), "\"Plan\" is public. Allow Claude to change it for the rest of this conversation?");
        assert_eq!(Ruling::Unknown.question("Plan"), "Claude couldn't check who can see \"Plan\". Allow Claude to change it?");
        assert_eq!(Ruling::Unknown.question(""), "Claude couldn't check who can see this artifact. Allow Claude to change it?");
    }

    #[test]
    fn share_modes_follow_the_probe() {
        assert_eq!(share_mode(None, None), ("owner".to_string(), false));
        assert_eq!(share_mode(Some("org"), Some("v1")), ("org".to_string(), false));
        assert_eq!(share_mode(Some("org"), None), ("org".to_string(), true));
        assert_eq!(share_mode(Some("external"), Some("")), ("users".to_string(), true));
        assert_eq!(share_mode(Some("weird"), None), ("unknown".to_string(), true));
    }

    fn view(mode: Mode, can_prompt: bool) -> View<'static> {
        View { cwd: Path::new("/"), mode, can_prompt, interactive: true, outside: false, edits_ask: false, write_asks: &|_| true }
    }

    fn turn(origin: &str) -> Turn {
        Turn { origin: Some(origin.into()), subagent: false }
    }

    #[test]
    fn a_new_artifact_nobody_can_be_asked_about_is_refused() {
        let message = |denial: Option<Denial>| denial.map(|denial| denial.message);
        let asked = view(Mode::Default, true);
        assert_eq!(message(create_refusal(&asked, &turn("human"), true)), None);
        assert_eq!(message(create_refusal(&view(Mode::Default, false), &turn("human"), false)).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(message(create_refusal(&view(Mode::BypassPermissions, true), &turn("human"), false)).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(message(create_refusal(&view(Mode::DontAsk, true), &turn("human"), true)).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(message(create_refusal(&view(Mode::DontAsk, true), &turn("human"), false)), None);
        assert_eq!(message(create_refusal(&asked, &turn("peer"), false)).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(message(create_refusal(&asked, &turn("channel"), false)).as_deref(), Some(CREATE_UNASKABLE));
        let printed = View { interactive: false, ..view(Mode::Default, true) };
        assert_eq!(message(create_refusal(&printed, &turn("sdk"), true)).as_deref(), Some(CREATE_UNPROVABLE));
        assert_eq!(message(create_refusal(&printed, &turn("sdk"), false)), None);
    }

    #[test]
    fn a_plugin_prompt_that_joined_the_turn_leaves_a_stdio_create_nobody_s() {
        let person = json!({"type": "user", "message": {"role": "user", "content": "make a page"}, "origin": {"kind": "human"}});
        let tool_result = json!({"type": "user", "toolUseResult": {"ok": true}, "message": {"role": "user", "content": []}});
        let plugin = json!({"type": "attachment", "attachment": {"type": "queued_command", "commandMode": "prompt", "origin": {"kind": "plugin", "name": "ci"}}});
        let queued_person = json!({"type": "attachment", "attachment": {"type": "queued_command", "commandMode": "prompt"}});
        let notification = json!({"type": "attachment", "attachment": {"type": "queued_command", "commandMode": "task-notification", "origin": {"kind": "task-notification"}}});
        assert!(!joined_by_plugin(&[person.clone(), tool_result.clone()]));
        assert!(joined_by_plugin(&[person.clone(), plugin.clone(), tool_result.clone()]));
        assert!(joined_by_plugin(&[person.clone(), plugin.clone(), notification, tool_result.clone()]));
        assert!(!joined_by_plugin(&[person.clone(), plugin.clone(), queued_person, tool_result.clone()]));
        assert!(!joined_by_plugin(&[plugin, person, tool_result]));
        let asked = view(Mode::Default, true);
        let joined = vec![json!({"type": "user", "origin": {"kind": "human"}}), json!({"type": "attachment", "attachment": {"type": "queued_command", "commandMode": "prompt", "origin": {"kind": "plugin", "name": "ci"}}})];
        assert_eq!(create_refusal_with(&asked, &turn("human"), true, || joined).map(|denial| denial.message), None);
    }

    #[test]
    fn a_turn_a_scheduled_run_started_or_joined_refuses_a_new_artifact() {
        let asked = view(Mode::Default, true);
        let fire = json!({"type": "user", "isMeta": true, "origin": {"kind": "task-notification", "subkind": "scheduled-trigger", "fireReason": "cron"}});
        let other_notice = json!({"type": "user", "isMeta": true, "origin": {"kind": "task-notification"}});
        let tool_result = json!({"type": "user", "toolUseResult": {"ok": true}});
        let person = json!({"type": "user", "origin": {"kind": "human"}});
        let joined_fire = json!({"type": "attachment", "attachment": {"type": "queued_command", "commandMode": "task-notification", "origin": {"kind": "task-notification", "subkind": "scheduled-trigger"}}});
        let refused = |turn: &Turn, rows: Vec<Value>| create_refusal_with(&asked, turn, true, || rows).map(|denial| denial.message);
        assert_eq!(refused(&turn("task-notification"), vec![fire.clone(), tool_result.clone()]).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(refused(&turn("task-notification"), vec![other_notice, tool_result.clone()]), None, "only a scheduled-trigger fire counts");
        assert_eq!(refused(&turn("human"), vec![person.clone(), joined_fire.clone(), tool_result.clone()]), None, "the person's own words started it");
        assert_eq!(refused(&turn("sdk"), vec![person, joined_fire, tool_result.clone()]).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(refused(&Turn { origin: Some("task-notification".into()), subagent: true }, vec![fire, tool_result]), None);
    }

    #[test]
    fn a_compacted_turn_keeps_what_started_it() {
        let asked = view(Mode::Default, true);
        let summary = |uuid: &str| json!({"type": "user", "isCompactSummary": true, "uuid": uuid});
        let tool_result = json!({"type": "user", "toolUseResult": {"ok": true}});
        let refused = |rows: Vec<Value>| create_refusal_with(&asked, &turn("sdk"), true, || rows).map(|denial| denial.message);
        note_replaced_turn_start("summary-scheduled", ReplacedTurnStart { by_scheduled_trigger: true, ..Default::default() });
        note_replaced_turn_start("summary-outsider", ReplacedTurnStart { by_outsider: true, ..Default::default() });
        note_replaced_turn_start("summary-plugin", ReplacedTurnStart { joined_by_plugin: true, ..Default::default() });
        assert_eq!(refused(vec![summary("summary-scheduled"), tool_result.clone()]).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(refused(vec![summary("summary-outsider"), tool_result.clone()]).as_deref(), Some(CREATE_UNASKABLE));
        assert_eq!(refused(vec![summary("summary-unmarked"), tool_result.clone()]), None);
        assert!(joined_by_plugin(&[summary("summary-plugin"), tool_result.clone()]));
        assert_eq!(refused(vec![summary("summary-scheduled"), json!({"type": "user", "origin": {"kind": "human"}}), tool_result]), None);
        let fire = json!({"type": "user", "isMeta": true, "origin": {"kind": "task-notification", "subkind": "scheduled-trigger"}});
        let person = json!({"type": "user", "origin": {"kind": "human"}});
        let joined_fire = json!({"type": "attachment", "attachment": {"type": "queued_command", "origin": {"kind": "task-notification", "subkind": "scheduled-trigger"}}});
        let peer = json!({"type": "user", "origin": {"kind": "peer"}});
        assert_eq!(replaced_turn_start(&[fire]), ReplacedTurnStart { by_scheduled_trigger: true, ..Default::default() });
        assert_eq!(replaced_turn_start(&[person, joined_fire]), ReplacedTurnStart::default());
        assert_eq!(replaced_turn_start(&[peer]), ReplacedTurnStart { by_outsider: true, ..Default::default() });
    }

    #[test]
    fn only_a_person_s_answer_to_the_notice_ask_confirms_the_create() {
        let stamped = json!({USER_ONLY_ASK: true});
        note_decision("toolu_person", "user_temporary");
        assert!(create_confirmed(&stamped, "toolu_person"));
        assert!(!create_confirmed(&stamped, "toolu_person"));
        note_decision("toolu_hook", "hook");
        assert!(!create_confirmed(&stamped, "toolu_hook"));
        note_decision("toolu_unstamped", "user_permanent");
        assert!(!create_confirmed(&Value::Null, "toolu_unstamped"));
        assert!(!create_confirmed(&stamped, "toolu_never_decided"));
    }

    #[test]
    fn a_job_run_for_someone_else_does_not_count_as_a_stdio_session() {
        fn env<'a>(pairs: &'a [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> + 'a {
            move |name: &str| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())
        }
        assert!(!job_session(&env(&[])));
        assert!(job_session(&env(&[("CLAUDE_CODE_ACTION", "true")])));
        assert!(!job_session(&env(&[("CLAUDE_CODE_ACTION", "false")])));
        assert!(job_session(&env(&[("CLAUDE_JOB_DIR", "/jobs/abc")])));
        assert!(!job_session(&env(&[("CLAUDE_JOB_DIR", "")])));
        for kind in ["bg", "daemon", "daemon-worker"] {
            assert!(job_session(&env(&[("CLAUDE_CODE_SESSION_KIND", kind)])), "{kind}");
        }
        assert!(!job_session(&env(&[("CLAUDE_CODE_SESSION_KIND", "cli")])));
    }

    #[test]
    fn publish_consent_includes_page_edits_and_supporting_files() {
        let input = json!({"action":"publish","file_path":"index.html","files":{"style.css":"style.css"},"edits":[{"old_str":"before","new_str":"after"}]});
        let view = View { cwd: Path::new("/"), mode: Mode::Default, can_prompt: false, interactive: false, outside: false, edits_ask: true, write_asks: &|_| false };
        let Some(Check::Ask(ask)) = check(&view, &input) else { panic!("expected publish consent") };
        assert_eq!(ask.message, "Claude wants to publish \"index.html\", uploading it to claude.ai (Anthropic's servers) to host as a page. It stays private to you until you share it. Also makes 1 edit to that file on disk. Also uploads 1 supporting file.");
        assert_eq!(supporting_notice(1, 1, true), " Also uploads 1 supporting file. Also removes 1 file from its current version. The other published files stay.");
    }

    #[test]
    fn a_read_file_save_asks_only_where_a_write_would_ask() {
        let slug = "readfile-save-ask-fixture";
        lock(&SHARES).insert(slug.to_string(), Share {
            mode: "private".into(),
            shared_live: false,
            role: Some("owner".into()),
            title: None,
            external: false,
            probe_failed: false,
            probe_error: None,
            writers: Writers::default(),
            outside_audience: None,
        });
        let input = json!({"action": "read_file", "url": format!("https://claude.ai/code/artifact/{slug}"), "path": "a.txt", "out_dir": "/nonexistent-artifact-dest"});
        let allowed = View { cwd: Path::new("/"), mode: Mode::Default, can_prompt: true, interactive: true, outside: false, edits_ask: false, write_asks: &|_| false };
        assert!(matches!(files_check(&allowed, &input), Check::Allow("other")));
        let asked = View { write_asks: &|_| true, ..allowed };
        let Check::Ask(ask) = files_check(&asked, &input) else { panic!("a save where a Write asks is asked about") };
        assert!(ask.message.contains("save \"a.txt\""), "{}", ask.message);
        lock(&SHARES).remove(slug);
    }

    #[test]
    fn a_database_read_saves_without_asking_where_a_write_would_not_ask() {
        let input = json!({"action": "read_db", "url": "https://claude.ai/code/artifact/0123456789abcdef0123456789abcdef", "out_dir": "/scratchpad-fixture"});
        let allowed = View { cwd: Path::new("/"), mode: Mode::Default, can_prompt: true, interactive: true, outside: false, edits_ask: false, write_asks: &|_| false };
        assert!(read_db_check(&allowed, &input).is_none());
        let asked = View { write_asks: &|_| true, ..allowed };
        let Some(Check::Ask(ask)) = read_db_check(&asked, &input) else { panic!("a save where a Write asks is asked about") };
        assert!(ask.message.starts_with("Claude wants to save documents from the database of"), "{}", ask.message);
    }

    #[test]
    fn a_create_from_a_type_is_asked_naming_its_title() {
        let input = json!({"action": "publish", "type_url": "https://claude.ai/code/artifact/0b8e7c52-5b8a-4a32-9d63-2f1e3c4b5a69", "title": "Q3 [draft] deck"});
        let Some(Check::Ask(ask)) = check(&view(Mode::Default, true), &input) else { panic!("asks") };
        assert_eq!(
            ask.message,
            "Claude wants to create a new private artifact on claude.ai from an artifact type, titled \"Q3 draft deck\". Its page was written by that type's publisher; no local file is uploaded.\n\ntype: https://claude.ai/code/artifact/0b8e7c52-5b8a-4a32-9d63-2f1e3c4b5a69"
        );
        assert_eq!((ask.reason_type, ask.approvable), ("other", true));
        assert!(!asked(&input).unwrap().always_allow);
    }

    #[test]
    fn a_create_from_a_type_is_refused_where_it_cannot_be_asked_or_named() {
        let bad = json!({"action": "publish", "type_url": "https://example.com/x"});
        let Some(Check::Deny(denial)) = check(&view(Mode::Default, true), &bad) else { panic!("refuses") };
        assert_eq!(denial.message, TYPE_URL_BAD);
        let plan = json!({"action": "publish", "type_url": "https://claude.ai/code/artifact/0b8e7c52-5b8a-4a32-9d63-2f1e3c4b5a69"});
        let Some(Check::Deny(denial)) = check(&view(Mode::Plan, false), &plan) else { panic!("refuses") };
        assert_eq!(denial.message, TYPE_PLAN_REFUSAL);
    }

    #[test]
    fn an_outside_audience_the_probe_reported_makes_the_publish_say_outsiders_were_invited() {
        assert_eq!(outside_audience(Some(true), None), Some(true));
        assert_eq!(outside_audience(None, Some(true)), Some(true), "a probe silent about it keeps the invitation");
        assert_eq!(outside_audience(None, Some(false)), None);
        assert_eq!(outside_audience(Some(false), Some(true)), Some(false));
        let slug = "outside-audience-fixture";
        let owned = |role: &str, probe_failed: bool, outside: Option<bool>| Share {
            mode: "org".into(),
            shared_live: true,
            role: Some(role.into()),
            title: None,
            external: false,
            probe_failed,
            probe_error: None,
            writers: Writers::default(),
            outside_audience: outside,
        };
        lock(&SHARES).insert(slug.to_string(), owned("owner", false, Some(true)));
        assert!(outsiders_invited(slug));
        lock(&SHARES).insert(slug.to_string(), owned("writer", false, Some(true)));
        assert!(!outsiders_invited(slug), "only the owner's own artifact says so");
        lock(&SHARES).insert(slug.to_string(), owned("owner", true, Some(true)));
        assert!(!outsiders_invited(slug), "not after a failed probe");
        lock(&SHARES).insert(slug.to_string(), owned("owner", false, Some(false)));
        assert!(!outsiders_invited(slug));
        lock(&SHARES).remove(slug);
    }

    #[test]
    fn the_publish_prompt_stops_offering_dont_ask_again_after_a_turn_the_user_did_not_start() {
        let sid = "4c1d2e3f-0a1b-4c2d-8e3f-5a6b7c8d9e0f";
        let typed = json!({"type": "user", "sessionId": sid, "origin": {"kind": "human"}, "message": {"role": "user", "content": "publish it"}});
        let result = json!({"type": "user", "sessionId": sid, "toolUseResult": {}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}});
        let meta = json!({"type": "user", "sessionId": sid, "isMeta": true, "message": {"role": "user", "content": "<system-reminder>x</system-reminder>"}});
        let continued = json!({"type": "user", "sessionId": sid, "origin": {"kind": "auto-continuation"}, "message": {"role": "user", "content": "go on"}});
        assert!(own_words_only(&[typed.clone(), result.clone(), meta, continued], sid));
        for foreign in [
            json!({"type": "user", "sessionId": sid, "origin": {"kind": "task-notification"}, "message": {"role": "user", "content": "<task-notification/>"}}),
            json!({"type": "user", "sessionId": sid, "origin": {"kind": "peer"}, "message": {"role": "user", "content": "hi"}}),
            json!({"type": "system", "sessionId": sid, "subtype": "compact_boundary"}),
            json!({"type": "user", "sessionId": sid, "isCompactSummary": true, "message": {"role": "user", "content": "summary"}}),
            json!({"type": "attachment", "sessionId": sid, "attachment": {"type": "queued_command", "commandMode": "task-notification", "prompt": "done"}}),
        ] {
            assert!(!own_words_only(&[typed.clone(), foreign.clone()], sid), "{foreign}");
            let mut elsewhere = foreign.clone();
            elsewhere["sessionId"] = json!("other");
            let mut sidechain = foreign;
            sidechain["isSidechain"] = json!(true);
            assert!(own_words_only(&[typed.clone(), elsewhere, sidechain], sid));
        }

        let input = json!({"action": "publish", "file_path": "/artifact-485-fixture/page.html"});
        let asked_with = |facts: Facts| {
            capped(&mut lock(&FACTS), key(&input), facts);
            let Some(Check::Ask(ask)) = check(&view(Mode::Default, true), &input) else { panic!("a publish asks") };
            assert!(ask.approvable);
            asked(&input).unwrap()
        };
        let own = asked_with(Facts::default());
        assert!(own.always_allow && !own.vetoed);
        let after = asked_with(Facts { foreign: true, ..Facts::default() });
        assert!(!after.always_allow && after.vetoed);
        let subagent = asked_with(Facts { turn: Turn { origin: None, subagent: true }, ..Facts::default() });
        assert!(!subagent.always_allow && subagent.vetoed);
        lock(&ASKED).remove(&key(&input));
        lock(&FACTS).remove(&key(&input));
    }

    #[test]
    fn a_rewind_past_the_turn_the_user_did_not_start_offers_dont_ask_again_again() {
        let sid = "6e1d2e3f-0a1b-4c2d-8e3f-5a6b7c8d9e10";
        let row = |uuid: &str, parent: Option<&str>, extra: Value| {
            let mut row = json!({"type": "user", "sessionId": sid, "uuid": uuid, "parentUuid": parent, "message": {"role": "user", "content": "x"}});
            if let (Some(row), Value::Object(extra)) = (row.as_object_mut(), extra) {
                row.extend(extra);
            }
            row
        };
        let typed = row("u1", None, json!({"origin": {"kind": "human"}}));
        let answer = json!({"type": "assistant", "sessionId": sid, "uuid": "a1", "parentUuid": "u1", "message": {"role": "assistant", "content": []}});
        let notified = row("u2", Some("a1"), json!({"origin": {"kind": "task-notification"}}));
        let after = json!({"type": "assistant", "sessionId": sid, "uuid": "a2", "parentUuid": "u2", "message": {"role": "assistant", "content": []}});
        let retyped = row("u3", Some("a1"), json!({"origin": {"kind": "human"}}));
        let rows = vec![typed.clone(), answer.clone(), notified, after, retyped];
        let mut held = Held::default();
        for row in &rows {
            held.note(row);
        }
        assert!(!own_words_only(held.chain(Some("a2")), sid), "the result is on the chain before the rewind");
        assert!(own_words_only(held.chain(Some("u3")), sid), "the rewind cut it");
        assert!(!own_words_only(&rows, sid));

        let boundary = json!({"type": "system", "subtype": "compact_boundary", "sessionId": sid, "uuid": "b1", "parentUuid": null, "logicalParentUuid": "u3"});
        let summary = row("u4", Some("b1"), json!({"isCompactSummary": true}));
        held.note(&boundary);
        held.note(&summary);
        assert!(!own_words_only(held.chain(Some("u4")), sid));
        let tool = json!({"type": "user", "sessionId": sid, "uuid": "r1", "parentUuid": "u3", "toolUseResult": {"stdout": "ok"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}});
        held.note(&tool);
        assert!(own_words_only(held.chain(Some("r1")), sid));
    }
}
